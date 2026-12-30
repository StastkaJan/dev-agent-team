# LAN workers, Plan 1: Core remote execution — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** An issue-track run started with `dat start <key> --on <worker>` runs its agent jobs, gates, stack box and worktree git on another dat root (a LAN worker), reached through a stdio RPC, while the laptop keeps the state machine, the DB, push and PR creation.

**Architecture:** `flow.rs` stops calling `runner`, `gates`, `stack` and the worktree `git` functions directly and goes through `App::executor(ctx) -> Arc<dyn Executor>`. `LocalExecutor` wraps today's code unchanged. `RemoteExecutor` sends every call as a durable, idempotent op to `dat worker daemon` (a unix-socket server on the worker that runs the same `LocalExecutor` behind its own trust checks), over a pluggable transport command: `ssh … dat worker rpc --root <root>`, or `dat worker rpc --root <dir>` for loopback tests. Code travels as git's smart protocol tunnelled through the same RPC (`ext::dat worker relay …` on both ends, each side showing only the refs the other may fetch); the agent's commits are fetched back into the laptop's `refs/dat/run/<key>` after every checkpoint, and push/PR use that ref.

**Tech Stack:** Rust 2021 (rustc 1.96), tokio (`net`, `process`, `io-util`, `sync`, `time`, `macros`), serde/serde_json, base64 0.22 (already a workspace dependency), rusqlite, git ≥ 2.40, Docker + Sysbox for stack boxes.

**Spec:** `docs/superpowers/specs/2026-10-27-lan-workers-design.md` (binding, including §11a). This plan covers §3.1, §3.2, §4, §5, the `workers:` entry of §7.1 and the loopback part of §10. Plans 2–4 cover `files:`/host images (§6), placement/capacity/migration (§7.2, §8) and setup/status/doctor/app (§7.3, §9). **The §10 flaky-network relay test (a relay that drops the connection every N seconds; the run must reach PR_DRAFT) is scheduled in Plan 3**, together with `WAITING_WORKER` and migration, which the same harness exercises. As in spec §11a, the laptop's upload-pack shows only per-attempt export refs (`refs/dat-export/<id>/<sha>`) and hides everything else, `HEAD` included (Task 8).

## Global Constraints

- No new crates. `base64 = { workspace = true }` is added to `crates/dat/Cargo.toml`: it is already in `[workspace.dependencies]` and in `Cargo.lock` (used by `crates/proxy`), and chunks are base64 by spec §4.2. tokio's `sync` feature is listed explicitly in the workspace (it was enabled only through another crate); no other feature changes. Stdio pipes use `std` threads because tokio has no `io-std` here.
- Random ids (op ids, tunnel ids, export ids) come from `runner::random_key()` (32 hex chars). No uuid.
- Run cargo with `CARGO_HOME=/tmp/dat-cargo-home` (the user's `~/.cargo` registry points at a dead USB drive). Add `--offline` if the network is down.
- Test command: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat`; baseline before Task 1 is 101 passing tests. Several name filters go after `--`: `cargo test -q -p dat -- a b c`. Every task ends with every result line `test result: ok.` and `0 failed`.
- Conventional commits, summary ≤ 72 characters, ending with the trailer `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Protocol (spec §4.2): one JSON object per line; handshake `{"op":"hello","version":N,"client":"…"}` → `{"ok":{"version":N,"worker":"…"}}`; a mismatch fails with "update dat on <worker>"; ping every 10 s; chunks at most 1 MiB. Each connection end has separate reader and writer tasks; outgoing queues and tunnel inputs are bounded.
- Durability (spec §4.3): every op lives in `<worker root>/data/worker/ops/<id>/` with `status`, `events.jsonl` (seq-numbered), `result` (plus `meta.json`); tokens and file contents are never written there, and stream lines have the job token blanked. Reconnect backoff 1, 2, 4 … 30 s. Events are applied on the laptop once per (op, seq). Daemon restart fails running ops with `WorkerRestarted` after removing this root's stale containers and the lost jobs' allowlists, before the socket binds. Ops nobody followed for 24 h are abandoned; op dirs (and their worker job dirs) older than 7 days are deleted. Tunnel ops are never resumed: a dropped transfer is a new op.
- Trust boundary: the worker daemon checks everything it gets from a laptop: worktrees under its `data/worktrees`, keys, full commit ids for every revision, `git check-ref-format` branches, workspace sub-paths (relative, no `..`, no symlinks), no `/refs` mounts from the laptop, no `setup_host` (spec §11a). Each laptop reaps only boxes it started (`hello`'s client id).
- Code sync (spec §5, §11a): worker repos at `<worker root>/data/repos/remote/<repo>.git`, first fetch `--depth=20` (`stack.history_depth` overrides), commits carry the laptop's `user.name`/`user.email`, fetch-back only `refs/heads/<run branch>` into the laptop's `refs/dat/run/<key>`, `fetch.fsckObjects` on both sides and `git fsck --connectivity-only` on the fetched tip before `synced_sha` moves. No credentials on the worker.
- `workers:` lives only in `config/local/<profile>/profile.yaml`; in a team layer, profile load fails with "workers belong in config/local/…".
- Out of scope, seams only: `files:` shipping, worker-built host images and synced `/refs` (Plan 2); `capacity()`, `busy`, placement, `run_on`, `WAITING_WORKER`, migration and the flaky-network relay test (Plan 3); `dat worker setup|check|status|list`, `dat stack ls` machine column, doctor, the app (Plan 4). In Plan 1 a run goes to a worker only with `--on`, and only for repositories without `files:`, `preload_images` and `setup_host`.
- Loopback e2e costs Claude quota: it runs only with `DAT_WORKER_E2E=1`, uses `--model haiku`, and is a script, not a cargo test.
- Expect `dead_code` warnings for worker code between Task 1 and Task 7; they are gone once the CLI wires it up. Don't add `#[allow(dead_code)]`.

---

## File Structure

| File | Status | Responsibility |
|---|---|---|
| `crates/dat/src/executor.rs` | create | `Executor` trait, serializable call types (`JobSpec`, `GateSpec`, `GitOp`, …), `LocalExecutor` wrapping runner/gates/stack/git |
| `crates/dat/src/worker/mod.rs` | create | module root, typed errors (`WorkerRestarted`, `WorkerLost`, `VersionMismatch`), `settled_err`, `hostname()` |
| `crates/dat/src/worker/proto.rs` | create | RPC codec: `Msg`, `encode`/`decode`, chunks, `SeqGate`, handshake check |
| `crates/dat/src/worker/ops.rs` | create | `OpStore`: durable op dirs, seq-numbered events, atomic verdicts, restart/cleanup |
| `crates/dat/src/worker/daemon.rs` | create | the worker's socket server: sessions (reader + writer task), start/follow/cancel/ping, trust checks, op dispatch, box owners, git tunnels, stale cleanup |
| `crates/dat/src/worker/remote.rs` | create | `RemoteExecutor`: transport, connection, resume, reconnect, `Executor` impl, laptop end of the tunnels |
| `crates/dat/src/worker/tunnel.rs` | create | git plumbing for the tunnel: `ext::` URLs, fetch, upload-pack args, export refs, byte pumps |
| `crates/dat/src/worker/pipe.rs` | create | `dat worker rpc` and `dat worker relay` (stdio ↔ unix socket), daemon start on demand |
| `crates/dat/src/worker/testing.rs` | create | test-only executors (`FakeExecutor`, `ScriptedExecutor`), a raw protocol client, git helpers |
| `crates/dat/tests/worker_cli.rs` | create | process-level test of `dat worker rpc`/`daemon`; also makes cargo build `target/debug/dat` for unit tests |
| `crates/dat/src/flow.rs` | modify | issue track through `App::executor`; `Ctx.worker/remote_op/synced_sha`; settle after restart; remote sync, fetch-back, publish; reaper split |
| `crates/dat/src/runner.rs` | modify | `load_prompt`, `run_with` (raw lines), `check_workspace`, `redact`, `root_label`, serializable `Outcome` |
| `crates/dat/src/gates.rs` | modify | serializable `GateResult`, root label on gate containers |
| `crates/dat/src/stack.rs` | modify | `teardown` public; `reap(…, owned_only)`; orphan pass spares kept keys |
| `crates/dat/src/git.rs` | modify | `remove_worktree`, `valid_sha`, `check_branch`, `update_ref`, `delete_ref`, `fsck_connectivity`, `fresh_start`, `push_ref`, `config_get` |
| `crates/dat/src/config.rs` | modify | serializable `Agent`, `Workspace` |
| `crates/dat/src/profile.rs` | modify | serializable `Repo` & co, `Stack.history_depth`, `Profile.workers`, `Worker` validation, team-layer guard |
| `crates/dat/src/main.rs` | modify | `mod executor; mod worker;`, global `--root`, `dat worker daemon|rpc|relay`, `dat start --on`, machine column in `dat status` |
| `crates/core/src/stream.rs` | modify | serde derives on `ErrorKind`, `Tokens` |
| `Cargo.toml`, `crates/dat/Cargo.toml` | modify | tokio `sync` listed; `base64 = { workspace = true }` |
| `scripts/worker-loopback-e2e.sh` | create | opt-in loopback e2e with fault injection |
| `.claude/skills/dat-sandbox-e2e/SKILL.md` | modify | "LAN worker loopback" section |

---

### Task 1: RPC codec

**Files:**
- Create: `crates/dat/src/worker/mod.rs`, `crates/dat/src/worker/proto.rs`
- Modify: `crates/dat/src/main.rs:1-17` (module list), `crates/dat/Cargo.toml`
- Test: `crates/dat/src/worker/proto.rs` (`mod tests`)

**Interfaces:**
- Consumes: nothing.
- Produces:
  - `worker::proto::VERSION: u32 = 1`, `CHUNK_MAX: usize = 1 << 20`
  - `enum Msg { Hello{version,client}, Ok(Value), Error(String), Start{id,op,args}, Started{id,status,seq}, Follow{id,from_seq}, Event{id,seq,data}, Result{id,ok:Option<Value>,err:Option<String>}, Cancel{id}, Ping(u64), Pong(u64), Chunk{id,seq,b64,eof}, Relay{id,git_protocol} }`
  - `Msg::chunk(id: &str, seq: u64, data: &[u8]) -> Msg`, `Msg::chunk_eof(id: &str, seq: u64) -> Msg`
  - `fn encode(m: &Msg) -> String`, `fn decode(line: &str) -> Result<Msg>`, `fn unb64(s: &str) -> Result<Vec<u8>>`
  - `async fn write_msg<W: AsyncWrite + Unpin>(w: &mut W, m: &Msg) -> Result<()>`
  - `struct SeqGate { pub next: u64 }`, `SeqGate::new(next: u64)`, `fn accept(&mut self, seq: u64) -> Result<bool>`
  - `fn check_hello_reply(worker: &str, reply: &Msg) -> Result<String>`
  - `worker::{WorkerRestarted, VersionMismatch{worker,theirs}, WorkerLost{worker,secs,last}}`, `worker::RESTARTED: &str`, `worker::hostname() -> String`

- [ ] **Step 1: Add the dependency and the module skeleton**

In `crates/dat/Cargo.toml` add under `[dependencies]`, after `anyhow`:

```toml
base64 = { workspace = true }
```

In the root `Cargo.toml`, list tokio's `sync` feature explicitly (the worker code uses
`mpsc`, `watch` and `oneshot`; today it is enabled only through another crate):

```toml
tokio = { version = "1", features = ["rt-multi-thread", "macros", "process", "io-util", "time", "net", "sync"] }
```

In `crates/dat/src/main.rs`, add `mod worker;` after `mod stack;` (line 17).

Create `crates/dat/src/worker/mod.rs`:

```rust
//! LAN workers (docs/superpowers/specs/2026-10-27-lan-workers-design.md): the RPC between the
//! laptop's `dat serve` and `dat worker daemon` on another machine.

pub mod proto;

/// Result text of ops the daemon failed at startup; the laptop maps it to `WorkerRestarted`.
pub const RESTARTED: &str = "WorkerRestarted: the worker's dat daemon restarted while this op ran";

/// The worker's daemon restarted while an op ran: the laptop redoes the job from its checkpoint.
#[derive(Debug)]
pub struct WorkerRestarted;

impl std::fmt::Display for WorkerRestarted {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(RESTARTED)
    }
}
impl std::error::Error for WorkerRestarted {}

/// The worker speaks another protocol version; never retried.
#[derive(Debug)]
pub struct VersionMismatch {
    pub worker: String,
    pub theirs: u32,
}

impl std::fmt::Display for VersionMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "update dat on {}: it speaks protocol {}, this dat speaks {}", self.worker, self.theirs, proto::VERSION)
    }
}
impl std::error::Error for VersionMismatch {}

/// No connection to the worker for longer than the reconnect limit (Plan 3 turns this into
/// WAITING_WORKER; in Plan 1 the run escalates).
#[derive(Debug)]
pub struct WorkerLost {
    pub worker: String,
    pub secs: u64,
    pub last: String,
}

impl std::fmt::Display for WorkerLost {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "worker {} unreachable for {} s: {}", self.worker, self.secs, self.last)
    }
}
impl std::error::Error for WorkerLost {}

/// This machine's name, for the handshake.
pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "localhost".into())
}
```

- [ ] **Step 2: Write the failing tests**

Create `crates/dat/src/worker/proto.rs` with only the tests first:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn wire(m: &Msg, line: &str) {
        let want: Value = serde_json::from_str(line).unwrap();
        let got: Value = serde_json::from_str(&encode(m)).unwrap();
        assert_eq!(got, want, "encode {m:?}");
        assert_eq!(&decode(line).unwrap(), m, "decode {line}");
        assert_eq!(&decode(&format!("{line}\n")).unwrap(), m, "a trailing newline is part of the framing");
    }

    #[test]
    fn messages_match_the_wire_format() {
        wire(&Msg::Hello { version: 1, client: "laptop".into() }, r#"{"op":"hello","version":1,"client":"laptop"}"#);
        wire(&Msg::Ok(json!({"version": 1, "worker": "desk"})), r#"{"ok":{"version":1,"worker":"desk"}}"#);
        wire(&Msg::Error("bad".into()), r#"{"error":"bad"}"#);
        wire(&Msg::Start { id: "a1".into(), op: "git".into(), args: json!({"wt": "/w"}) }, r#"{"start":{"id":"a1","op":"git","args":{"wt":"/w"}}}"#);
        wire(&Msg::Started { id: "a1".into(), status: "running".into(), seq: 0 }, r#"{"started":{"id":"a1","status":"running","seq":0}}"#);
        wire(&Msg::Follow { id: "a1".into(), from_seq: 3 }, r#"{"follow":{"id":"a1","from_seq":3}}"#);
        wire(&Msg::Event { id: "a1".into(), seq: 3, data: json!({"line": "x"}) }, r#"{"event":{"id":"a1","seq":3,"data":{"line":"x"}}}"#);
        wire(&Msg::Result { id: "a1".into(), ok: Some(json!({"v": 1})), err: None }, r#"{"result":{"id":"a1","ok":{"v":1}}}"#);
        wire(&Msg::Result { id: "a1".into(), ok: None, err: Some("boom".into()) }, r#"{"result":{"id":"a1","err":"boom"}}"#);
        wire(&Msg::Cancel { id: "a1".into() }, r#"{"cancel":{"id":"a1"}}"#);
        wire(&Msg::Ping(4), r#"{"ping":4}"#);
        wire(&Msg::Pong(4), r#"{"pong":4}"#);
        wire(&Msg::chunk("t", 0, b"hi"), r#"{"chunk":{"id":"t","seq":0,"b64":"aGk="}}"#);
        wire(&Msg::chunk_eof("t", 1), r#"{"chunk":{"id":"t","seq":1,"eof":true}}"#);
        wire(&Msg::Relay { id: "t".into(), git_protocol: "version=2".into() }, r#"{"relay":{"id":"t","git_protocol":"version=2"}}"#);
    }

    #[test]
    fn garbage_is_an_error() {
        assert!(decode("not json").is_err());
        assert!(decode(r#"{"bogus":1}"#).is_err());
        assert!(decode(r#"{"op":"hello"}"#).is_err(), "hello needs a version");
    }

    #[test]
    fn chunks_carry_bytes_up_to_one_mebibyte() {
        let big: Vec<u8> = (0..CHUNK_MAX).map(|i| (i % 251) as u8).collect();
        let Msg::Chunk { b64, eof, .. } = decode(&encode(&Msg::chunk("t", 7, &big))).unwrap() else { panic!("not a chunk") };
        assert!(!eof);
        assert_eq!(unb64(&b64).unwrap(), big);
        use base64::Engine;
        let too_big = base64::engine::general_purpose::STANDARD.encode(vec![0u8; CHUNK_MAX + 1]);
        assert!(unb64(&too_big).is_err());
    }

    #[test]
    fn seq_gate_drops_duplicates_and_refuses_gaps() {
        let mut g = SeqGate::new(0);
        assert!(g.accept(0).unwrap());
        assert!(!g.accept(0).unwrap(), "a replayed event is applied once");
        assert!(g.accept(2).is_err(), "a gap is a bug, not something to paper over");
        assert!(g.accept(1).unwrap());
        assert_eq!(g.next, 2);
    }

    #[test]
    fn handshake_checks_the_version() {
        assert_eq!(check_hello_reply("desk", &Msg::Ok(json!({"version": VERSION, "worker": "desk-pc"}))).unwrap(), "desk-pc");
        let e = check_hello_reply("desk", &Msg::Ok(json!({"version": 99, "worker": "desk-pc"}))).unwrap_err();
        assert!(e.downcast_ref::<crate::worker::VersionMismatch>().is_some());
        assert!(e.to_string().starts_with("update dat on desk"), "{e}");
        assert!(check_hello_reply("desk", &Msg::Pong(1)).is_err());
    }
}
```

- [ ] **Step 3: Run the tests to verify they fail**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat worker::proto`
Expected: compile errors, e.g. `cannot find type `Msg` in this scope`.

- [ ] **Step 4: Write the codec**

Put this above the tests in `crates/dat/src/worker/proto.rs`:

```rust
//! RPC messages between the laptop and `dat worker daemon` (spec §4.2): one JSON object per
//! line. Every message is `{"<kind>": …}` except the handshake, `{"op":"hello",…}`.

use anyhow::{bail, ensure, Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncWrite, AsyncWriteExt};

/// Protocol version; laptop and worker must match.
pub const VERSION: u32 = 1;
/// Bulk data (git tunnel bytes) per chunk, at most.
pub const CHUNK_MAX: usize = 1 << 20;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Msg {
    /// Handshake; encoded by hand as `{"op":"hello",…}`.
    #[serde(skip)]
    Hello { version: u32, client: String },
    /// Handshake reply: `{"version": N, "worker": "<name>"}`.
    Ok(Value),
    /// A message the other side could not handle.
    Error(String),
    /// Start op `op` under the laptop's `id`; an id the daemon knows is not started twice.
    Start {
        id: String,
        op: String,
        #[serde(default)]
        args: Value,
    },
    /// Reply to `start`: the op's state (`running`, `done`, `failed`, `cancelled`, `abandoned`,
    /// or `error: …` when it could not be created) and its next event seq.
    Started { id: String, status: String, seq: u64 },
    /// Stored events with `seq >= from_seq`, then live ones, then the result.
    Follow { id: String, from_seq: u64 },
    Event { id: String, seq: u64, data: Value },
    Result {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ok: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        err: Option<String>,
    },
    Cancel { id: String },
    Ping(u64),
    Pong(u64),
    /// Tunnel bytes, base64; `eof` closes the receiving side's input.
    Chunk {
        id: String,
        seq: u64,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        b64: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        eof: bool,
    },
    /// First line from `dat worker relay`: which tunnel it is. `git_protocol` forwards
    /// `GIT_PROTOCOL` if git sets it; for `ext::` it doesn't, so tunnels speak protocol v0.
    Relay {
        id: String,
        #[serde(default)]
        git_protocol: String,
    },
}

impl Msg {
    pub fn chunk(id: &str, seq: u64, data: &[u8]) -> Msg {
        assert!(data.len() <= CHUNK_MAX, "chunk of {} bytes", data.len());
        Msg::Chunk { id: id.into(), seq, b64: B64.encode(data), eof: false }
    }

    pub fn chunk_eof(id: &str, seq: u64) -> Msg {
        Msg::Chunk { id: id.into(), seq, b64: String::new(), eof: true }
    }
}

/// One line, without the newline.
pub fn encode(m: &Msg) -> String {
    match m {
        Msg::Hello { version, client } => json!({"op": "hello", "version": version, "client": client}).to_string(),
        m => serde_json::to_string(m).expect("rpc messages serialize"),
    }
}

pub fn decode(line: &str) -> Result<Msg> {
    let v: Value = serde_json::from_str(line.trim()).context("rpc: not a JSON line")?;
    if v["op"] == "hello" {
        let version = v["version"].as_u64().context("rpc: hello without a version")?;
        return Ok(Msg::Hello { version: version as u32, client: v["client"].as_str().unwrap_or_default().into() });
    }
    serde_json::from_value(v).context("rpc: unknown message")
}

pub fn unb64(s: &str) -> Result<Vec<u8>> {
    let data = B64.decode(s).context("rpc: chunk is not base64")?;
    ensure!(data.len() <= CHUNK_MAX, "rpc: chunk of {} bytes is over the 1 MiB limit", data.len());
    Ok(data)
}

pub async fn write_msg<W: AsyncWrite + Unpin>(w: &mut W, m: &Msg) -> Result<()> {
    let mut line = encode(m);
    line.push('\n');
    w.write_all(line.as_bytes()).await?;
    w.flush().await?;
    Ok(())
}

/// Applies each seq once and in order: replays after a reconnect are skipped.
#[derive(Debug, Clone, Copy)]
pub struct SeqGate {
    pub next: u64,
}

impl SeqGate {
    pub fn new(next: u64) -> Self {
        Self { next }
    }

    /// True when `seq` is the next one; false for one already applied.
    pub fn accept(&mut self, seq: u64) -> Result<bool> {
        if seq < self.next {
            return Ok(false);
        }
        ensure!(seq == self.next, "rpc: sequence gap, expected {} but got {seq}", self.next);
        self.next += 1;
        Ok(true)
    }
}

/// The daemon's reply to `hello`; returns the worker's own name.
pub fn check_hello_reply(worker: &str, reply: &Msg) -> Result<String> {
    match reply {
        Msg::Ok(v) => {
            let theirs = v["version"].as_u64().unwrap_or(0) as u32;
            if theirs != VERSION {
                return Err(crate::worker::VersionMismatch { worker: worker.into(), theirs }.into());
            }
            Ok(v["worker"].as_str().unwrap_or(worker).to_string())
        }
        Msg::Error(e) => bail!("{worker}: {e}"),
        other => bail!("{worker}: unexpected handshake reply {other:?}"),
    }
}
```

- [ ] **Step 5: Run the tests to verify they pass**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat worker::proto`
Expected: `test result: ok. 5 passed`.

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat`
Expected: `test result: ok.` with `0 failed` (warnings about unused worker items are fine).

- [ ] **Step 6: Commit**

```bash
git add Cargo.toml crates/dat/Cargo.toml Cargo.lock crates/dat/src/main.rs crates/dat/src/worker
git commit -m "feat(worker): RPC codec for laptop-worker messages

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 2: Serializable run types and raw stream lines

**Files:**
- Modify: `crates/core/src/stream.rs:41` (`Tokens`), `:185` (`ErrorKind`)
- Modify: `crates/dat/src/config.rs:3-52` (`Workspace`, `Agent`)
- Modify: `crates/dat/src/profile.rs:5,68-185,236-270` (serde derives, `Stack.history_depth`)
- Modify: `crates/dat/src/runner.rs:110-272` (`docker_args` root label, `Outcome`, `load_prompt`, `check_workspace`, `redact`, `run`, `run_with`, `spawn`)
- Modify: `crates/dat/src/gates.rs:20-26,48-56` (`GateResult`, root label on gate containers)
- Modify: `crates/dat/src/stack.rs:1210-1215` (`teardown` public)
- Test: `crates/dat/src/runner.rs`, `crates/dat/src/profile.rs` (`mod tests`)

**Interfaces:**
- Consumes: nothing new.
- Produces:
  - `runner::load_prompt(a: &Agent) -> Result<(String, String)>` — `(prompt with _common.md, schema)`
  - `runner::run_with(job: &Job<'_>, schema: &str, prompt: &str, on_line: impl FnMut(&str, &Signal)) -> Result<Outcome>`
  - `runner::run(job, on_signal: impl FnMut(&Signal))` unchanged signature
  - `runner::check_workspace(a: &Agent, wt: &Path) -> Result<()>`: workspace sub-paths are relative, without `..`, and no component in the worktree is a symlink (called by `run_with`; the worker daemon calls it up front too)
  - `runner::redact(line: &str, secret: &str) -> String`: the job token blanked in each stream line before the transcript write and `on_line`
  - `runner::root_label(root: &Path) -> String` = `dat.root=<root>`, set on agent and gate containers, so a restarted daemon or `dat serve` removes only its own root's containers
  - `Outcome` (now also `Clone`), `GateResult` (now also `Clone, PartialEq`), `config::Agent`, `config::Workspace`: `Serialize + Deserialize`
  - `profile::{Repo, Stack, NetworkMode, PreloadImage, Layout, Commands, PrRules, Boxes}`: `Serialize`
  - `profile::Stack.history_depth: Option<u32>`
  - `dat_core::stream::{ErrorKind, Tokens}`: `Serialize + Deserialize`
  - `stack::teardown(root: &Path, key: &str) -> Result<()>` (public, not test-only)
  - Stream lines in `data/jobs/<id>/stream.jsonl` never contain the job's token

- [ ] **Step 1: Write the failing tests**

Append inside `mod tests` of `crates/dat/src/runner.rs`:

```rust
    #[test]
    fn prompt_gets_the_common_part_and_the_schema_travels_as_text() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("prompts")).unwrap();
        std::fs::write(tmp.path().join("prompts/lead.md"), "Lead.").unwrap();
        std::fs::write(tmp.path().join("prompts/_common.md"), "Shared.").unwrap();
        std::fs::write(tmp.path().join("s.json"), "{\"type\":\"object\"}").unwrap();
        let mut a = agent("rw", &[], &[]);
        a.prompt = tmp.path().join("prompts/lead.md");
        a.output_schema = tmp.path().join("s.json");
        let (prompt, schema) = load_prompt(&a).unwrap();
        assert_eq!(prompt, "Lead.\n\nShared.");
        assert_eq!(schema, "{\"type\":\"object\"}");
        a.output_schema = tmp.path().join("missing.json");
        assert!(load_prompt(&a).unwrap_err().to_string().contains("missing.json"));
    }

    #[test]
    fn workspace_paths_stay_inside_the_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("wt");
        std::fs::create_dir_all(wt.join("tests")).unwrap();
        assert!(check_workspace(&agent("rw", &["tests"], &["tests/qa"]), &wt).is_ok(), "missing paths are created later");
        for bad in ["../outside", "/etc", "tests/../../x", ""] {
            assert!(check_workspace(&agent("rw", &[bad], &[]), &wt).is_err(), "{bad:?}");
        }
        // An agent replaced a mounted sub-path with a link to a host directory.
        std::os::unix::fs::symlink("/etc", wt.join("src")).unwrap();
        let e = check_workspace(&agent("ro", &[], &["src/conf"]), &wt).unwrap_err().to_string();
        assert!(e.contains("symlink"), "{e}");
    }

    #[test]
    fn tokens_are_blanked_in_stream_lines() {
        assert_eq!(redact(r#"{"env":"T=sekrit"}"#, "sekrit"), r#"{"env":"T=<redacted>"}"#);
        assert_eq!(redact("plain", ""), "plain");
    }

    #[test]
    fn containers_carry_their_root() {
        let a = agent("rw", &[], &[]);
        let job = Job { id: "j1", agent: &a, worktree: None, job_dir: Path::new("/r/data/jobs/j1"),
            token: &("T".to_string(), "v".to_string()), model_override: None, proxy_key: "k1", refs: &[] };
        assert!(docker_args(&job, "1000:1000", "{}", "role").join(" ").contains("--label dat.root=/r "));
    }

    #[test]
    fn outcome_and_agent_round_trip_as_json() {
        let out = Outcome {
            output: Some(serde_json::json!({"status": "done"})), is_error: true, error: Some(ErrorKind::Transient),
            text: Some("t".into()), cost_usd: 0.25, tokens: dat_core::stream::Tokens { input: 1, output: 2, cache_read: 3, cache_write: 4 },
            models: serde_json::json!({"haiku": {}}), timed_out: false, max_turns: true,
        };
        let back: Outcome = serde_json::from_value(serde_json::to_value(&out).unwrap()).unwrap();
        assert_eq!(format!("{back:?}"), format!("{out:?}"));
        let a = agent("ro", &["tests"], &["tests/qa"]);
        let back: Agent = serde_json::from_value(serde_json::to_value(&a).unwrap()).unwrap();
        assert_eq!(format!("{back:?}"), format!("{a:?}"));
    }
```

Append inside `mod tests` of `crates/dat/src/profile.rs`:

```rust
    #[test]
    fn repos_round_trip_as_json_for_workers() {
        let repo: Repo = serde_yaml::from_str(r#"
vcs: gitlab
source: /src/atlas
uat: {url: "https://uat"}
commands: {test: "npm test"}
stack:
  compose: docker-compose.yml
  service: app
  preload_images: [atlas-rabbit, {image: atlas-app, context: _docker/app, build_args: {UID: "1000"}}]
  network: open
  history_depth: 50
"#).unwrap();
        let back: Repo = serde_json::from_value(serde_json::to_value(&repo).unwrap()).unwrap();
        assert_eq!(format!("{back:?}"), format!("{repo:?}"));
        assert_eq!(back.stack.unwrap().history_depth, Some(50));
        let plain: Repo = serde_yaml::from_str("vcs: local\nstack: {dockerfile: D}").unwrap();
        assert_eq!(plain.stack.unwrap().history_depth, None);
    }
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat -- round_trip prompt_gets workspace_paths tokens_are_blanked containers_carry`
Expected: compile errors: `cannot find function `load_prompt``, `cannot find function `check_workspace``, `the trait `Serialize` is not implemented for `Outcome``.

- [ ] **Step 3: Add the derives**

`crates/core/src/stream.rs` line 41:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct Tokens {
```

and line 185:

```rust
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum ErrorKind {
```

`crates/dat/src/config.rs`: change line 4 to `use serde::{Deserialize, Serialize};`, then

```rust
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Workspace {
```

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Agent {
```

`crates/dat/src/gates.rs` line 20:

```rust
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct GateResult {
```

`crates/dat/src/profile.rs`: change line 5 to `use serde::{Deserialize, Serialize};` and add `Serialize` to the derive lists of `PrRules`, `Layout`, `Commands`, `Stack`, `NetworkMode`, `PreloadImage`, `Boxes` and `Repo`, e.g.

```rust
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PrRules {
```

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stack {
```

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NetworkMode {
```

```rust
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PreloadImage {
```

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Boxes {
```

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Repo {
```

(`Layout` and `Commands` get `#[derive(Debug, Clone, Default, Serialize, Deserialize)]`.)

Add the depth field at the end of `Stack`, after `network`:

```rust
    /// Commits of history a worker fetches the first time (spec §5); default 20.
    #[serde(default)]
    pub history_depth: Option<u32>,
```

- [ ] **Step 4: Split `runner::run`**

In `crates/dat/src/runner.rs` replace the `Outcome` derive (line 180) with

```rust
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Outcome {
```

and replace `pub async fn run` and the head of `async fn spawn` (lines 194–227 and the `on_signal(&signal);` call at line 239) so the three functions read:

```rust
/// Role prompt (with the sibling `_common.md` appended) and output schema of `a`, as text, so
/// a job can run on a machine without this checkout's prompts/ and schemas/.
pub fn load_prompt(a: &Agent) -> Result<(String, String)> {
    let schema = std::fs::read_to_string(&a.output_schema)
        .with_context(|| format!("schema {}", a.output_schema.display()))?;
    let mut prompt = std::fs::read_to_string(&a.prompt)
        .with_context(|| format!("prompt {}", a.prompt.display()))?;
    if let Ok(common) = std::fs::read_to_string(a.prompt.with_file_name("_common.md")) {
        prompt = format!("{prompt}\n\n{common}");
    }
    Ok((prompt, schema))
}

/// Workspace sub-paths are relative and without `..`, and no part of one may be a symlink in the
/// worktree: an agent could otherwise point it at a host directory for the next job to mount.
pub fn check_workspace(a: &Agent, wt: &Path) -> Result<()> {
    for p in a.workspace.readonly.iter().chain(&a.workspace.writable) {
        let rel = Path::new(p);
        anyhow::ensure!(!p.is_empty() && rel.components().all(|c| matches!(c, std::path::Component::Normal(_))),
            "workspace path {p:?} must be relative, without `..`");
        let mut at = wt.to_path_buf();
        for c in rel.components() {
            at.push(c);
            anyhow::ensure!(!std::fs::symlink_metadata(&at).is_ok_and(|m| m.file_type().is_symlink()),
                "workspace path {p:?}: {} is a symlink", at.display());
        }
    }
    Ok(())
}

/// `line` with `secret` (the job's token) blanked, before it is stored or forwarded.
pub fn redact(line: &str, secret: &str) -> String {
    if secret.is_empty() { line.to_string() } else { line.replace(secret, "<redacted>") }
}

/// Docker label of the containers a dat root starts: a loopback worker shares the laptop's
/// Docker, and each side cleans up only its own.
pub fn root_label(root: &Path) -> String {
    format!("dat.root={}", root.display())
}

/// Runs the job; `on_signal` sees every stream signal as it arrives (quota updates).
pub async fn run(job: &Job<'_>, mut on_signal: impl FnMut(&Signal)) -> Result<Outcome> {
    let (prompt, schema) = load_prompt(job.agent)?;
    run_with(job, &schema, &prompt, |_, signal| on_signal(signal)).await
}

/// `run` with the prompt and schema already loaded. `on_line` sees each raw stream line with
/// its signal: a worker forwards the raw lines into the laptop's transcript.
pub async fn run_with(job: &Job<'_>, schema: &str, prompt: &str, on_line: impl FnMut(&str, &Signal)) -> Result<Outcome> {
    let a = job.agent;
    if let Some(wt) = job.worktree {
        check_workspace(a, wt)?;
        // Bind sources must exist, else docker creates them root-owned.
        for p in a.workspace.readonly.iter().chain(&a.workspace.writable) {
            std::fs::create_dir_all(wt.join(p))?;
        }
    }
    let allow = allow_dir(job.job_dir).join(job.proxy_key);
    std::fs::write(&allow, a.egress.join("\n"))?;
    let _cleanup = ContainerCleanup { name: format!("dat-{}", job.id), allow };
    spawn(job, schema, prompt, on_line).await
}

async fn spawn(job: &Job<'_>, schema: &str, prompt: &str, mut on_line: impl FnMut(&str, &Signal)) -> Result<Outcome> {
```

and inside `spawn`'s read loop replace

```rust
            writeln!(transcript, "{line}")?;
            let signal = parse_line(&line);
            on_signal(&signal);
```

with

```rust
            let line = redact(&line, &job.token.1);
            writeln!(transcript, "{line}")?;
            let signal = parse_line(&line);
            on_line(&line, &signal);
```

In `docker_args`, right after `let mut args = base_args(job.id, uid_gid, &job.token.0, job.proxy_key);`, add:

```rust
    // job_dir is <root>/data/jobs/<id>.
    if let Some(root) = job.job_dir.ancestors().nth(3) {
        args.extend(["--label".into(), root_label(root)]);
    }
```

In `crates/dat/src/gates.rs` `run_cmd`, change the first `.args([...])` line of the `docker run` command to:

```rust
        .args(["run", "--rm", "--init", "--name", &container, "--label", "dat.job", "--label", &crate::runner::root_label(root), "--network", NETWORK, "--user"])
```

- [ ] **Step 5: Make `stack::teardown` public**

In `crates/dat/src/stack.rs` replace

```rust
/// Teardown under the key lock (waits for a run using the box to finish its command).
#[cfg(test)]
async fn teardown(root: &Path, key: &str) -> Result<()> {
```

with

```rust
/// Teardown under the key lock (waits for a run using the box to finish its command). Unlike
/// `down`, a key with no box is not an error.
pub async fn teardown(root: &Path, key: &str) -> Result<()> {
```

- [ ] **Step 6: Run the tests to verify they pass**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat`
Expected: `test result: ok.` with `0 failed` (the 101 existing tests plus 6 new ones).

- [ ] **Step 7: Commit**

```bash
git add crates/core/src/stream.rs crates/dat/src
git commit -m "refactor(runner): serializable job types and raw stream lines

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---
### Task 3: `Executor` trait, `LocalExecutor`, issue track through `App::executor`

No behaviour change: every run still executes here, through `LocalExecutor`, which calls the
same functions `flow.rs` called before. The existing suite is the main check.

**Files:**
- Create: `crates/dat/src/executor.rs`
- Modify: `crates/dat/src/main.rs:1-17` (`mod executor;`)
- Modify: `crates/dat/src/git.rs` (add `remove_worktree`, `valid_sha`, `check_branch`)
- Modify: `crates/dat/src/stack.rs:1394-1418` (`reap` gains `owned_only`; orphan pass spares kept keys)
- Modify: `crates/dat/src/flow.rs` (`agent_job`, `adopt_pr`, `ensure_worktree`, `light_work`, `chunk`, `implement`, `green_fix`, `review_loop`, `pr_draft`, `ci_wait`, `target`, `sweep_box`, `reap_boxes`; new `executor`, `gate_spec`, `run_gate`)
- Test: `crates/dat/src/executor.rs`, `crates/dat/src/git.rs`, `crates/dat/src/stack.rs` (`mod tests`)

**Interfaces:**
- Consumes: `runner::load_prompt`, `runner::run_with`, serde derives (Task 2), `stack::teardown`.
- Produces (all in `crate::executor`):
  - `type BoxFut<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>`
  - `type LineSink<'a> = &'a mut (dyn FnMut(&str, &Signal) + Send + 'a)`
  - `const DEFAULT_HISTORY_DEPTH: u32 = 20`
  - `struct JobSpec { id, agent: Agent, prompt, schema, input: Value, worktree: Option<PathBuf>, token: (String, String), proxy_key, refs: Vec<(String, PathBuf)> }`
  - `struct GateSpec { key, repo_name, repo: Repo, wt: PathBuf, base_sha: Option<String>, managed: bool }`, `enum GateKind { Setup, Tests, Green }`
  - `enum GitOp { Head, Diff{base,stat}, ChangedFiles{base}, CommitAll{message}, ResetTo{sha}, Squash{base,message} }`, `enum GitOut { Text(String), Files(Vec<String>), Commit(Option<String>), Done }`
  - `struct WorktreeSpec { key, repo_name, branch, start, #[serde(skip)] source: Option<PathBuf> }`
  - `struct SyncSpec { repo, wants: Vec<String>, depth: u32, author_name: Option<String>, author_email: Option<String>, export: String, #[serde(skip)] source: PathBuf }` (`export` is filled by `RemoteExecutor` per attempt)
  - `struct FetchSpec { repo, key, branch, #[serde(skip)] source: PathBuf }`
  - `struct Reaped { removed: Vec<String>, failed: Vec<(String, String, bool)> }`
  - `trait Executor: Send + Sync` with `worker`, `sync_code`, `fetch_commits`, `prepare_worktree`, `restart`, `forget`, `agent_job(spec, op: &str, on_line)`, `resume_job(op: &str, job: &str, on_line)`, `cancel(op)`, `gate(spec, kind, sink)`, `git(wt, op)`, `sweep(key, sink)`, `teardown(key)`, `reap(keep)` (signatures below)
  - helpers on `dyn Executor`: `head`, `diff`, `changed_files`, `commit_all`, `reset_to`, `squash`
  - `struct LocalExecutor { root, boxes, owned_only }`, `LocalExecutor::new(root: &Path, boxes: Boxes)`, `bare_repo(&self, repo: &str) -> Result<PathBuf>`
  - `App::executor(&self, ctx: &Ctx) -> Result<Arc<dyn Executor>>`, `App::gate_spec(&self, key, ctx) -> Result<GateSpec>`, `App::run_gate(&self, key, ctx, kind) -> Result<Vec<GateResult>>`
  - `git::remove_worktree(wt: &Path) -> Result<()>`, `git::valid_sha(s: &str) -> bool` (40 or 64 lowercase hex), `git::check_branch(name: &str) -> Result<()>` (a name git accepts that can't pass for an option)
  - `stack::reap(root, keep, owned_only: bool)`; `owned_only` (a worker daemon) reaps only boxes with a box dir in its root and skips the orphan network and allowlist passes; the orphan pass never touches `keep` keys

- [ ] **Step 1: Write the failing test**

Create `crates/dat/src/executor.rs` containing only:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::sync::Arc;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    #[test]
    fn git_ops_round_trip_as_json() {
        for op in [GitOp::Head, GitOp::Diff { base: "b".into(), stat: true }, GitOp::ChangedFiles { base: "b".into() },
            GitOp::CommitAll { message: "m".into() }, GitOp::ResetTo { sha: "s".into() }, GitOp::Squash { base: "b".into(), message: "m".into() }] {
            let back: GitOp = serde_json::from_value(serde_json::to_value(&op).unwrap()).unwrap();
            assert_eq!(back, op);
        }
        let spec = WorktreeSpec { key: "K".into(), repo_name: "r".into(), branch: "b".into(), start: "s".into(), source: Some("/laptop/src".into()) };
        let sent = serde_json::to_value(&spec).unwrap();
        assert!(sent.get("source").is_none(), "the laptop's paths stay on the laptop: {sent}");
    }

    #[tokio::test]
    async fn local_executor_runs_the_worktree_git_of_a_run() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        git(&src, &["init", "-q", "-b", "master"]);
        git(&src, &["config", "user.email", "t@example.invalid"]);
        git(&src, &["config", "user.name", "t"]);
        std::fs::write(src.join("a.txt"), "1").unwrap();
        git(&src, &["add", "."]);
        git(&src, &["commit", "-qm", "init"]);

        let exec: Arc<dyn Executor> = Arc::new(LocalExecutor::new(tmp.path(), Default::default()));
        assert_eq!(exec.worker(), None);
        let spec = WorktreeSpec { key: "K-1".into(), repo_name: "r".into(), branch: "dat-K-1".into(), start: "master".into(), source: Some(src.clone()) };
        let wt = exec.prepare_worktree(&spec).await.unwrap();
        assert_eq!(wt, tmp.path().join("data/worktrees/K-1"));
        let base = exec.head(&wt).await.unwrap();
        assert_eq!(exec.commit_all(&wt, "nothing").await.unwrap(), None);
        std::fs::write(wt.join("b.txt"), "2").unwrap();
        let c = exec.commit_all(&wt, "add b").await.unwrap().unwrap();
        assert_eq!(exec.changed_files(&wt, &base).await.unwrap(), ["b.txt"]);
        assert!(exec.diff(&wt, &base, true).await.unwrap().contains("b.txt"));
        std::fs::write(wt.join("junk"), "x").unwrap();
        exec.reset_to(&wt, &c).await.unwrap();
        assert!(!wt.join("junk").exists());
        std::fs::write(wt.join("c.txt"), "3").unwrap();
        exec.commit_all(&wt, "add c").await.unwrap();
        exec.squash(&wt, &base, "one commit").await.unwrap();
        assert_eq!(git(&wt, &["rev-list", "--count", &format!("{base}..HEAD")]), "1");

        std::fs::write(crate::gates::marker(&wt), "stamp").unwrap();
        exec.restart(&wt, "dat-K-1", "master").await.unwrap();
        assert_eq!(exec.head(&wt).await.unwrap(), base);
        assert!(!crate::gates::marker(&wt).exists(), "a restarted worktree reinstalls its dependencies");

        exec.forget("K-1").await.unwrap();
        assert!(!wt.exists());
        assert!(!git(&src, &["worktree", "list"]).contains("K-1"));
    }
}
```

Add `mod executor;` to `crates/dat/src/main.rs` after `mod db;`.

- [ ] **Step 2: Run the test to verify it fails**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat -- executor:: revs_and_branch orphan_networks`
Expected: compile errors: `cannot find type `GitOp``, `cannot find type `LocalExecutor``.

- [ ] **Step 3: Add the git helpers and their test**

Append inside `mod tests` of `crates/dat/src/git.rs`:

```rust
    #[test]
    fn revs_and_branch_names_are_checked() {
        assert!(valid_sha(&"a".repeat(40)) && valid_sha(&"0".repeat(64)));
        assert!(!valid_sha("main") && !valid_sha(&"A".repeat(40)) && !valid_sha("--output=/tmp/x"));
        assert!(check_branch("dat-K-1").is_ok() && check_branch("feature/x").is_ok());
        for bad in ["-x", "a..b", "a b", "", "x.lock", "--output=/tmp/x"] {
            assert!(check_branch(bad).is_err(), "{bad:?}");
        }
    }
```

Append to `crates/dat/src/git.rs` before `#[cfg(test)]`:

```rust
/// A full commit id (SHA-1 or SHA-256), as a worker accepts revisions from the laptop: never a
/// name or anything that could pass for an option.
pub fn valid_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A branch name git accepts and that can't pass for an option.
pub fn check_branch(name: &str) -> Result<()> {
    let ok = !name.starts_with('-')
        && Command::new("git").args(["check-ref-format", "--branch", name]).output().is_ok_and(|o| o.status.success());
    if !ok {
        bail!("invalid branch name {name:?}");
    }
    Ok(())
}
```

and also:

```rust
/// Removes a linked worktree and its registration in the repository. A worktree that is
/// already gone is fine.
pub fn remove_worktree(wt: &Path) -> Result<()> {
    if !wt.exists() {
        return Ok(());
    }
    let common = common_dir(wt)?;
    let out = Command::new("git").arg("--git-dir").arg(&common).args(["worktree", "remove", "--force"]).arg(wt).output()?;
    if !out.status.success() {
        std::fs::remove_dir_all(wt)?;
        let _ = Command::new("git").arg("--git-dir").arg(&common).args(["worktree", "prune"]).output();
    }
    Ok(())
}
```

- [ ] **Step 3b: `stack::reap` for a shared Docker**

Append inside `mod tests` of `crates/dat/src/stack.rs`:

```rust
    #[test]
    fn orphan_networks_spare_kept_owned_and_live_keys() {
        let b = |k: &str| BoxInfo { key: k.into(), repo: "r".into(), memory: 0, volume: String::new(), proxy_key: String::new(), managed: true, running: true };
        let labelled = ["live", "dir", "kept", "orphan", "orphan", ""].map(String::from).to_vec();
        let got = orphan_keys(labelled, &[b("live")], |k| k == "dir", |k| k == "kept");
        assert_eq!(got, ["orphan"], "a kept key may be a box being created: network first, container later");
    }
```

In `crates/dat/src/stack.rs`, replace `pub async fn reap` (lines 1394–1418) with:

```rust
/// Removes every managed box whose run no longer needs one (`keep` says which runs do).
/// Also finishes teardowns that removed the container but left the box dir (worktree was dirty),
/// and removes box networks, egress containers and box allowlists nothing owns any more.
/// Skips boxes a run holds the lock for. `owned_only` (a worker daemon): only boxes this root
/// made, and no orphan passes, since a laptop on the same Docker owns the rest.
pub async fn reap(root: &Path, keep: impl Fn(&str) -> bool, owned_only: bool) -> Result<(Vec<String>, Vec<ReapFailure>)> {
    let listed = list()?;
    let boxes: Vec<BoxInfo> = listed.iter().filter(|b| !owned_only || box_dir(root, &b.key).exists()).cloned().collect();
    let (removed, mut failed) = reap_with(root, &boxes, &keep, unix_now(), |key| async move { teardown_locked(root, &key).await }).await;
    if owned_only {
        return Ok((removed, failed));
    }
    let nets = docker(&["network", "ls", "--filter", "label=dat.box", "--format", "{{.Label \"dat.box\"}}"])?;
    let egress = docker(&["ps", "-a", "--filter", "label=dat.egress", "--format", "{{.Label \"dat.egress\"}}"])?;
    let labelled: Vec<String> = [nets, egress].iter()
        .flat_map(|o| String::from_utf8_lossy(&o.stdout).lines().map(|l| l.trim().to_string()).collect::<Vec<_>>())
        .collect();
    for key in orphan_keys(labelled, &listed, |k| box_dir(root, k).exists(), &keep) {
        if let Ok(Some(_lock)) = try_lock_key(root, &key) {
            if !box_dir(root, &key).exists() && !list()?.iter().any(|b| b.key == key) {
                if let Err(e) = box_net_down(&key) { failed.push((key.clone(), format!("{e:#}"), false)); }
            }
        }
    }
    reap_allowlists(root)?;
    Ok((removed, failed))
}

/// Keys with a box network or egress container but no box, no box dir, and not kept: a kept key
/// may be a box being created, whose network exists before its container.
fn orphan_keys(mut labelled: Vec<String>, boxes: &[BoxInfo], has_dir: impl Fn(&str) -> bool, keep: impl Fn(&str) -> bool) -> Vec<String> {
    labelled.retain(|k| !k.is_empty());
    labelled.sort();
    labelled.dedup();
    labelled.retain(|k| !boxes.iter().any(|b| &b.key == k) && !has_dir(k) && !keep(k));
    labelled
}
```

In `crates/dat/src/flow.rs` `reap_boxes`, change the call to

```rust
            Ok(keep) => match crate::stack::reap(&self.root, |k| keep.contains(k), false).await {
```

- [ ] **Step 4: Write `executor.rs`**

Put this above the tests in `crates/dat/src/executor.rs`:

```rust
//! The operations the issue track runs on the machine that owns a run (spec §3.1).
//! `LocalExecutor` is this machine and wraps runner/gates/stack/git unchanged;
//! `worker::remote::RemoteExecutor` sends each call to a LAN worker, whose daemon runs a
//! `LocalExecutor` of its own. Push, PRs, the tracker and the DB never go through here.

use crate::config::Agent;
use crate::gates::{self, GateResult};
use crate::profile::{Boxes, Repo};
use crate::runner::{self, Outcome};
use crate::{git, stack};
use anyhow::{bail, ensure, Result};
use dat_core::stream::Signal;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;
/// Each raw stream line of an agent job, with its parsed signal.
pub type LineSink<'a> = &'a mut (dyn FnMut(&str, &Signal) + Send + 'a);

/// Commits of history in a worker's first fetch of a repository (spec §5).
pub const DEFAULT_HISTORY_DEPTH: u32 = 20;

/// One agent job, owned and serializable: it may run on another machine. `prompt` and
/// `schema` are text because that machine has no copy of prompts/ and schemas/. `token` is
/// sent to a worker but never written to its disk (spec §4.3).
#[derive(Clone, Serialize, Deserialize)]
pub struct JobSpec {
    pub id: String,
    pub agent: Agent,
    pub prompt: String,
    pub schema: String,
    pub input: serde_json::Value,
    /// The run's worktree on the executing machine.
    pub worktree: Option<PathBuf>,
    pub token: (String, String),
    pub proxy_key: String,
    /// (repo name, git dir) on the executing machine, mounted at /refs/<name>.
    pub refs: Vec<(String, PathBuf)>,
}

/// A gate run's inputs; the executor adds its own root, box limits and event sink.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GateSpec {
    pub key: String,
    pub repo_name: String,
    pub repo: Repo,
    pub wt: PathBuf,
    pub base_sha: Option<String>,
    pub managed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GateKind {
    Setup,
    Tests,
    Green,
}

/// Git on a run's worktree (spec §3.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitOp {
    Head,
    Diff { base: String, stat: bool },
    ChangedFiles { base: String },
    CommitAll { message: String },
    ResetTo { sha: String },
    Squash { base: String, message: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitOut {
    Text(String),
    Files(Vec<String>),
    Commit(Option<String>),
    Done,
}

impl GitOut {
    fn text(self) -> Result<String> {
        match self {
            GitOut::Text(t) => Ok(t),
            other => bail!("git: expected text, got {other:?}"),
        }
    }

    fn done(self) -> Result<()> {
        match self {
            GitOut::Done => Ok(()),
            other => bail!("git: expected done, got {other:?}"),
        }
    }
}

/// A run's worktree at `start`. `source` is this machine's checkout; a worker has none and
/// uses the bare repository the git tunnel filled (`start` is then a synced commit).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeSpec {
    pub key: String,
    pub repo_name: String,
    pub branch: String,
    pub start: String,
    #[serde(skip)]
    pub source: Option<PathBuf>,
}

/// Laptop → worker code sync (spec §5): the commits a worker needs, at history `depth`.
/// The author identity is the laptop's, so the run's commits look the same on either machine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncSpec {
    pub repo: String,
    pub wants: Vec<String>,
    pub depth: u32,
    pub author_name: Option<String>,
    pub author_email: Option<String>,
    /// The laptop exports exactly `wants` as `refs/dat-export/<export>/<sha>` for one attempt;
    /// its upload-pack shows nothing else (filled by `RemoteExecutor`).
    #[serde(default)]
    pub export: String,
    /// The laptop's checkout, served by `git upload-pack`.
    #[serde(skip)]
    pub source: PathBuf,
}

/// Worker → laptop: the run branch into the laptop's `refs/dat/run/<key>`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FetchSpec {
    pub repo: String,
    pub key: String,
    pub branch: String,
    #[serde(skip)]
    pub source: PathBuf,
}

/// What a reaper pass removed, and its failures as (key, error, error changed).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Reaped {
    pub removed: Vec<String>,
    pub failed: Vec<(String, String, bool)>,
}

pub trait Executor: Send + Sync {
    /// The worker's name; `None` is this machine.
    fn worker(&self) -> Option<&str>;
    /// Makes `spec.wants` present on the executing machine. No-op here: the source is local.
    fn sync_code<'a>(&'a self, spec: &'a SyncSpec) -> BoxFut<'a, ()>;
    /// Fetches the run branch back; the fetched commit, or `None` when nothing travels.
    fn fetch_commits<'a>(&'a self, spec: &'a FetchSpec) -> BoxFut<'a, Option<String>>;
    fn prepare_worktree<'a>(&'a self, spec: &'a WorktreeSpec) -> BoxFut<'a, PathBuf>;
    /// Points the worktree's branch at `base` (discarding its work); setup reruns after.
    fn restart<'a>(&'a self, wt: &'a Path, branch: &'a str, base: &'a str) -> BoxFut<'a, ()>;
    /// Box teardown plus worktree removal (Plan 3's migration cleans an old worker with it).
    fn forget<'a>(&'a self, key: &'a str) -> BoxFut<'a, ()>;
    /// Runs one agent job. `op` is the caller's id for it: a worker resumes the same op after
    /// a reconnect or a laptop restart.
    fn agent_job<'a>(&'a self, spec: JobSpec, op: &'a str, on_line: LineSink<'a>) -> BoxFut<'a, Outcome>;
    /// Follows agent op `op` (job `job`), started before a `dat serve` restart, to its outcome.
    fn resume_job<'a>(&'a self, op: &'a str, job: &'a str, on_line: LineSink<'a>) -> BoxFut<'a, Outcome>;
    /// Stops an op started by an earlier `agent_job` call. No-op here.
    fn cancel<'a>(&'a self, op: &'a str) -> BoxFut<'a, ()>;
    fn gate<'a>(&'a self, spec: &'a GateSpec, kind: GateKind, sink: stack::Sink) -> BoxFut<'a, Vec<GateResult>>;
    fn git<'a>(&'a self, wt: &'a Path, op: GitOp) -> BoxFut<'a, GitOut>;
    /// Sweeps a running box's worktree before host git touches it (stack repos only).
    fn sweep<'a>(&'a self, key: &'a str, sink: stack::Sink) -> BoxFut<'a, ()>;
    fn teardown<'a>(&'a self, key: &'a str) -> BoxFut<'a, ()>;
    /// Removes every box except those of `keep`.
    fn reap<'a>(&'a self, keep: Vec<String>) -> BoxFut<'a, Reaped>;
}

impl<'e> dyn Executor + 'e {
    pub async fn head(&self, wt: &Path) -> Result<String> {
        self.git(wt, GitOp::Head).await?.text()
    }

    pub async fn diff(&self, wt: &Path, base: &str, stat: bool) -> Result<String> {
        self.git(wt, GitOp::Diff { base: base.into(), stat }).await?.text()
    }

    pub async fn changed_files(&self, wt: &Path, base: &str) -> Result<Vec<String>> {
        match self.git(wt, GitOp::ChangedFiles { base: base.into() }).await? {
            GitOut::Files(f) => Ok(f),
            other => bail!("git changed_files: unexpected {other:?}"),
        }
    }

    pub async fn commit_all(&self, wt: &Path, message: &str) -> Result<Option<String>> {
        match self.git(wt, GitOp::CommitAll { message: message.into() }).await? {
            GitOut::Commit(c) => Ok(c),
            other => bail!("git commit_all: unexpected {other:?}"),
        }
    }

    pub async fn reset_to(&self, wt: &Path, sha: &str) -> Result<()> {
        self.git(wt, GitOp::ResetTo { sha: sha.into() }).await?.done()
    }

    pub async fn squash(&self, wt: &Path, base: &str, message: &str) -> Result<()> {
        self.git(wt, GitOp::Squash { base: base.into(), message: message.into() }).await?.done()
    }
}

/// This machine: today's runner, gates, stack and git code.
#[derive(Debug, Clone)]
pub struct LocalExecutor {
    pub root: PathBuf,
    /// This machine's box limits: the laptop profile's, or a worker's own config/local/worker.
    pub boxes: Boxes,
    /// Worker daemon: reap only boxes this root made; a laptop on the same Docker has its own.
    pub owned_only: bool,
}

impl LocalExecutor {
    pub fn new(root: &Path, boxes: Boxes) -> Self {
        Self { root: root.to_path_buf(), boxes, owned_only: false }
    }

    /// The bare repository a worker fills through the git tunnel (spec §5).
    pub fn bare_repo(&self, repo: &str) -> Result<PathBuf> {
        stack::check_key(repo)?;
        Ok(self.root.join("data/repos/remote").join(format!("{repo}.git")))
    }

    fn worktree(&self, key: &str) -> PathBuf {
        self.root.join("data/worktrees").join(key)
    }

    fn has_box(&self, key: &str) -> bool {
        self.root.join("data/boxes").join(key).exists()
            || stack::list().map(|boxes| boxes.iter().any(|b| b.key == key)).unwrap_or(false)
    }
}

impl Executor for LocalExecutor {
    fn worker(&self) -> Option<&str> {
        None
    }

    fn sync_code<'a>(&'a self, _spec: &'a SyncSpec) -> BoxFut<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn fetch_commits<'a>(&'a self, _spec: &'a FetchSpec) -> BoxFut<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }

    fn prepare_worktree<'a>(&'a self, spec: &'a WorktreeSpec) -> BoxFut<'a, PathBuf> {
        Box::pin(async move {
            let source = match &spec.source {
                Some(s) => s.clone(),
                None => {
                    let bare = self.bare_repo(&spec.repo_name)?;
                    ensure!(bare.join("HEAD").is_file(), "repository {} was never synced to this worker", spec.repo_name);
                    bare
                }
            };
            let wt = self.worktree(&spec.key);
            git::prepare(&source, &wt, &spec.branch, &spec.start)?;
            Ok(wt)
        })
    }

    fn restart<'a>(&'a self, wt: &'a Path, branch: &'a str, base: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move {
            git::restart(wt, branch, base)?;
            let _ = std::fs::remove_file(gates::marker(wt));
            Ok(())
        })
    }

    fn forget<'a>(&'a self, key: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move {
            if self.has_box(key) {
                stack::teardown(&self.root, key).await?;
            }
            let wt = self.worktree(key);
            git::remove_worktree(&wt)?;
            let _ = std::fs::remove_file(gates::marker(&wt));
            Ok(())
        })
    }

    fn agent_job<'a>(&'a self, spec: JobSpec, _op: &'a str, on_line: LineSink<'a>) -> BoxFut<'a, Outcome> {
        Box::pin(async move {
            // Also heals proxy DNS after a network change, so transient retries can succeed.
            runner::ensure_network(&self.root)?;
            let job_dir = runner::job_dir(&self.root, &spec.id, &spec.input)?;
            let job = runner::Job {
                id: &spec.id,
                agent: &spec.agent,
                worktree: spec.worktree.as_deref(),
                job_dir: &job_dir,
                token: &spec.token,
                model_override: None,
                proxy_key: &spec.proxy_key,
                refs: &spec.refs,
            };
            runner::run_with(&job, &spec.schema, &spec.prompt, |line, signal| on_line(line, signal)).await
        })
    }

    fn resume_job<'a>(&'a self, _op: &'a str, job: &'a str, _on_line: LineSink<'a>) -> BoxFut<'a, Outcome> {
        Box::pin(async move { bail!("job {job} ran on this machine; it did not survive the restart") })
    }

    fn cancel<'a>(&'a self, _op: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn gate<'a>(&'a self, spec: &'a GateSpec, kind: GateKind, sink: stack::Sink) -> BoxFut<'a, Vec<GateResult>> {
        Box::pin(async move {
            let t = stack::Target {
                root: self.root.clone(), key: spec.key.clone(), repo_name: spec.repo_name.clone(), repo: spec.repo.clone(),
                wt: spec.wt.clone(), base_sha: spec.base_sha.clone(), boxes: self.boxes.clone(), managed: spec.managed, sink,
            };
            Ok(match kind {
                GateKind::Setup => gates::setup(&t).await?.into_iter().collect(),
                GateKind::Tests => gates::tests(&t).await?.into_iter().collect(),
                GateKind::Green => gates::green(&t).await?,
            })
        })
    }

    fn git<'a>(&'a self, wt: &'a Path, op: GitOp) -> BoxFut<'a, GitOut> {
        Box::pin(async move {
            Ok(match op {
                GitOp::Head => GitOut::Text(git::head(wt)?),
                GitOp::Diff { base, stat } => GitOut::Text(git::diff(wt, &base, stat)?),
                GitOp::ChangedFiles { base } => GitOut::Files(git::changed_files(wt, &base)?),
                GitOp::CommitAll { message } => GitOut::Commit(git::commit_all(wt, &message)?),
                GitOp::ResetTo { sha } => {
                    git::reset_to(wt, &sha)?;
                    GitOut::Done
                }
                GitOp::Squash { base, message } => {
                    git::squash(wt, &base, &message)?;
                    GitOut::Done
                }
            })
        })
    }

    fn sweep<'a>(&'a self, key: &'a str, sink: stack::Sink) -> BoxFut<'a, ()> {
        Box::pin(async move { stack::sweep_now(&self.root, key, &sink).await })
    }

    fn teardown<'a>(&'a self, key: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move { stack::teardown(&self.root, key).await })
    }

    fn reap<'a>(&'a self, keep: Vec<String>) -> BoxFut<'a, Reaped> {
        Box::pin(async move {
            let (removed, failed) = stack::reap(&self.root, |k| keep.iter().any(|x| x == k), self.owned_only).await?;
            Ok(Reaped { removed, failed })
        })
    }
}
```

- [ ] **Step 5: Run the executor tests**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat -- executor:: revs_and_branch orphan_networks`
Expected: `test result: ok. 4 passed`.

- [ ] **Step 6: Route `flow.rs` through the executor**

In `crates/dat/src/flow.rs`:

Replace the imports at lines 8 and 11 with

```rust
use crate::executor::{Executor, GateKind, GateSpec, JobSpec, LocalExecutor, WorktreeSpec};
use crate::gates::GateResult;
use crate::{db, git, pool, profile, runner};
```

```rust
use dat_core::stream::{ErrorKind, Signal};
```

Replace `fn agent_job` (lines 302–440) with:

```rust
    /// `finalize`: tool-less follow-up that only turns a finished run's final
    /// report into the structured output.
    async fn agent_job(&self, key: &str, ctx: &mut Ctx, role: &str, mut input: Value, finalize: bool) -> Result<Value> {
        if let (Some(text), Some(obj)) = (&ctx.instructions, input.as_object_mut()) {
            obj.insert("requester_instructions".into(), json!(text));
        }
        let mut agent = match ctx.package.as_ref().map(|s| s.package(&self.root)).transpose()? {
            Some(p) if p.engine == crate::packages::Engine::SingleAgent =>
                p.agent(&self.root, role, ctx.package.as_ref().is_some_and(|s| s.subagents))?,
            _ => self.agents.get(role).with_context(|| format!("role {role} not configured"))?.clone(),
        };
        if let Some(model) = &self.model_override { agent.model = model.clone(); }
        if finalize {
            agent.tools = vec!["Read".into()]; // only for /job/input.json
            agent.subagents = false;
            agent.workspace = crate::config::Workspace { mode: "none".into(), ..Default::default() };
            agent.max_turns = 2;
        }
        if let (Ok(repo), Some(obj)) = (self.repo(ctx), input.as_object_mut()) {
            let c = &repo.commands;
            if (c.setup_host.is_some() || c.setup.is_some()) && agent.workspace.mode == "rw" && !finalize {
                obj.insert("dependencies".into(), json!("Your sandbox has no network, so you cannot install packages. \
                    To add, remove or upgrade a dependency, edit the manifest (package.json / composer.json) and keep going; \
                    do not stop as blocked for that. After your job the orchestrator installs dependencies on the host, \
                    which updates the lockfile and node_modules/vendor, then runs the gates. If a gate fails, you get another \
                    round with the new packages installed. Code against the new API as far as you can read it (e.g. from /refs)."));
            }
        }
        if let Ok(repo) = self.repo(ctx) {
            agent.workspace.readonly = agent.workspace.readonly.iter().map(|p| repo.expand(p)).collect();
            agent.workspace.writable = agent.workspace.writable.iter().map(|p| repo.expand(p)).collect();
        }
        let exec = self.executor(ctx)?;
        let wt = ctx.worktree.clone();
        let refs = if agent.workspace.mode == "none" { vec![] } else { runner::refs(&self.root, &self.profile).await };
        let writes = agent.workspace.mode == "rw" || !agent.workspace.writable.is_empty();
        let _permit = self.sem.acquire().await?;
        let job_id = format!("{key}-{role}-{}", &runner::random_key()?[..8]);
        // This machine's copy of input.json and the transcript (the app reads them here).
        runner::job_dir(&self.root, &job_id, &input)?;
        let (prompt, schema) = runner::load_prompt(&agent)?;

        let mut transient_left: u64 = 3;
        for _ in 0..=self.creds.len() + transient_left as usize {
            let checkpoint = match (&wt, writes) {
                (Some(w), true) => Some(exec.head(w).await?),
                _ => None,
            };
            let cred_id = {
                let states: HashMap<_, _> = self.db(|c| {
                    self.creds.iter().map(|cr| Ok((cr.id.clone(), db::cred_state(c, &cr.id)?))).collect()
                })?;
                let mut running = self.running.lock().unwrap();
                let Some(id) = pool::select(&self.creds, &states, &running, ctx.sticky.as_deref(), db::now())
                else {
                    return Err(NoQuota.into());
                };
                *running.entry(id.clone()).or_default() += 1;
                id
            };
            let reservation = RunningCredential { running: &self.running, id: cred_id.clone() };
            let cred = self.creds.iter().find(|c| c.id == cred_id).unwrap();
            let mut state = self.db(|c| db::cred_state(c, &cred_id))?;
            state.last_used_at = Some(db::now());
            self.db(|c| db::event(c, Some(key), Some(&job_id), "job_started", &json!({"role": role, "credential": cred_id})))?;

            let spec = JobSpec {
                id: job_id.clone(), agent: agent.clone(), prompt: prompt.clone(), schema: schema.clone(),
                input: input.clone(), worktree: wt.clone(), token: cred.token(&self.root)?,
                proxy_key: runner::random_key()?, refs: refs.clone(),
            };
            let op = runner::random_key()?;
            let out = exec.agent_job(spec, &op, &mut |_: &str, sig: &Signal| pool::apply(&mut state, sig, db::now())).await;
            drop(reservation);
            let out = out?;
            self.db(|c| {
                db::save_cred_state(c, &state)?;
                db::event(c, Some(key), Some(&job_id), "job_finished", &json!({
                    "role": role, "credential": cred_id, "error": out.error.as_ref().map(|e| format!("{e:?}")),
                    "timed_out": out.timed_out, "cost_usd": out.cost_usd, "tokens": out.tokens, "models": out.models, "output": out.output}))
            })?;
            // Every arm below runs host git on the worktree (commit_all or reset_to).
            if wt.is_some() && writes {
                self.sweep_box(key, ctx).await?;
            }
            match (&out.error, out.output) {
                (Some(ErrorKind::Quota | ErrorKind::Auth), _) => {
                    if let (Some(w), Some(sha)) = (&wt, &checkpoint) {
                        exec.reset_to(w, sha).await?;
                    }
                    ctx.sticky = None;
                }
                (Some(ErrorKind::Transient), _) if transient_left > 0 => {
                    if let (Some(w), Some(sha)) = (&wt, &checkpoint) {
                        exec.reset_to(w, sha).await?;
                    }
                    transient_left -= 1;
                    // ponytail: fixed linear backoff (30/60/90 s); exponential if outages run longer.
                    tokio::time::sleep(std::time::Duration::from_secs(30 * (3 - transient_left))).await;
                }
                (_, Some(output)) if !out.is_error && output["status"] == "blocked" => {
                    bail!("{role} blocked: {}", output["summary"].as_str().unwrap_or_default());
                }
                (_, Some(mut output)) if !out.is_error => {
                    if let (Some(w), true) = (&wt, writes) {
                        exec.commit_all(w, &format!("wip({role}): {}", output["summary"].as_str().unwrap_or(""))).await?;
                    }
                    ctx.sticky = Some(cred_id);
                    output["_job"] = job_id.into(); // transcript: data/jobs/<id>/stream.jsonl
                    return Ok(output);
                }
                // Finished its work but ended with prose instead of the structured output:
                // keep the work, then ask (cheaply, no tools) for the output from its report.
                (None, None) if !out.is_error && !finalize && out.text.as_deref().is_some_and(|t| !t.trim().is_empty()) => {
                    if let (Some(w), true) = (&wt, writes) {
                        exec.commit_all(w, &format!("wip({role}): work before structured output")).await?;
                    }
                    self.event(key, "finalize", json!({"role": role, "job": job_id}))?;
                    return Box::pin(self.agent_job(key, ctx, role, json!({
                        "note": "Your previous run did the job but ended without returning the structured output. \
                            Its final report is in `final_report`. Do not redo the work: return the structured output \
                            now, filled from that report.",
                        "final_report": out.text,
                    }), true)).await;
                }
                _ if out.max_turns && !finalize => {
                    if let (Some(w), true) = (&wt, writes) {
                        exec.commit_all(w, &format!("wip({role}): ran out of turns")).await?;
                    }
                    return Err(OutOfTurns(role.into()).into());
                }
                _ => bail!("{role} failed (timed_out={}): {}", out.timed_out, out.text.unwrap_or_default()),
            }
        }
        Err(NoQuota.into())
    }
```

In `light_work` replace `let results = gates::green(&self.target(key, ctx)?).await?;` with

```rust
        let results = self.run_gate(key, ctx, GateKind::Green).await?;
```

In `adopt_pr` replace the block `if let (Some(wt), Some(branch)) = … { … }` (lines 725–731) with

```rust
        if let (Some(wt), Some(branch)) = (ctx.worktree.clone(), ctx.branch.clone()) {
            self.sweep_box(key, ctx).await?; // baseline gates may have started a box
            let exec = self.executor(ctx)?;
            exec.restart(&wt, &branch, &info.branch).await?;
            ctx.base_sha = Some(exec.head(&wt).await?);
            ctx.baseline_ok = None;
        }
```

Replace `fn ensure_worktree` (lines 744–773) with

```rust
    async fn ensure_worktree(&self, key: &str, ctx: &mut Ctx) -> Result<()> {
        let repo = self.repo(ctx)?.clone();
        if ctx.worktree.is_none() {
            let name = ctx.repo.clone().context("repository name")?;
            let source = repo.ensure_source(&self.root, &name).await?;
            let branch = self.profile.branch(key);
            let start = match ctx.existing_pr.as_ref().and_then(|p| p["branch"].as_str()) {
                Some(pr_branch) => pr_branch.to_string(),
                None => repo.base_branch()?,
            };
            let exec = self.executor(ctx)?;
            let wt = exec.prepare_worktree(&WorktreeSpec {
                key: key.into(), repo_name: name, branch: branch.clone(), start, source: Some(source),
            }).await?;
            ctx.base_sha = Some(exec.head(&wt).await?);
            ctx.branch = Some(branch);
            ctx.worktree = Some(wt);
            self.save_ctx(key, ctx)?;
        }
        if let Some(r) = self.run_gate(key, ctx, GateKind::Setup).await?.into_iter().next() {
            self.event(key, "gate", json!({"name": r.name, "ok": r.ok}))?;
            if !r.ok {
                bail!("setup failed:\n{}", r.output);
            }
        }
        if ctx.baseline_ok.is_none() {
            let ok = self.run_gate(key, ctx, GateKind::Tests).await?.into_iter().next().is_none_or(|r| r.ok);
            ctx.baseline_ok = Some(ok);
            self.event(key, "gate", json!({"name": "baseline", "ok": ok}))?;
            self.save_ctx(key, ctx)?;
        }
        Ok(())
    }
```

Replace `fn target`, `fn box_sink` and `fn sweep_box` (lines 824–847) with

```rust
    /// The machine that owns this run (spec §3.1).
    pub(crate) fn executor(&self, _ctx: &Ctx) -> Result<Arc<dyn Executor>> {
        Ok(Arc::new(LocalExecutor::new(&self.root, self.profile.boxes.clone())))
    }

    /// Gate inputs for this run; the executor adds its root, box limits and sink.
    pub(crate) fn gate_spec(&self, key: &str, ctx: &Ctx) -> Result<GateSpec> {
        Ok(GateSpec {
            key: key.into(), repo_name: ctx.repo.clone().context("repository name")?, repo: self.repo(ctx)?.clone(),
            wt: Self::wt(ctx)?, base_sha: ctx.base_sha.clone(), managed: true,
        })
    }

    /// Runs a gate on the run's machine; box events go to the run's event log.
    pub(crate) async fn run_gate(&self, key: &str, ctx: &Ctx, kind: GateKind) -> Result<Vec<GateResult>> {
        let spec = self.gate_spec(key, ctx)?;
        self.executor(ctx)?.gate(&spec, kind, self.box_sink(key)).await
    }

    fn box_sink(&self, key: &str) -> crate::stack::Sink {
        let (root, k) = (self.root.clone(), key.to_string());
        Arc::new(move |kind, data| {
            if let Ok(c) = db::open(&root.join("data/state.db")) { let _ = db::event(&c, Some(&k), None, kind, &data); }
        })
    }

    /// Box repos: a running stack may have created root-owned files since the last gate, which
    /// would break host git (`add -A`, `clean`). Sweep before git touches the worktree.
    async fn sweep_box(&self, key: &str, ctx: &Ctx) -> Result<()> {
        if self.repo(ctx).is_ok_and(|r| r.stack.is_some()) {
            self.executor(ctx)?.sweep(key, self.box_sink(key)).await?;
        }
        Ok(())
    }
```

In `chunk`, replace `ctx.chunk_base = Some(git::head(&wt)?);` with

```rust
                    ctx.chunk_base = Some(self.executor(ctx)?.head(&wt).await?);
```

and `let run = gates::tests(&self.target(key, ctx)?).await?;` with

```rust
                        let run = self.run_gate(key, ctx, GateKind::Tests).await?.into_iter().next();
```

In `implement`, replace the first line with

```rust
        let failing = self.run_gate(key, ctx, GateKind::Tests).await?.into_iter().next().map(|r| r.output).unwrap_or_default();
```

In `green_fix`, replace `let results = gates::green(&self.target(key, ctx)?).await?;` with

```rust
            let results = self.run_gate(key, ctx, GateKind::Green).await?;
```

In `review_loop`, add `let exec = self.executor(ctx)?;` after `let wt = Self::wt(ctx)?;` and replace both `git::diff(&wt, &since, false)?` with `exec.diff(&wt, &since, false).await?`.

In `pr_draft`, add `let exec = self.executor(ctx)?;` after `let base = …;`, replace `git::diff(&wt, &base, true)?` / `git::diff(&wt, &base, false)?` with `exec.diff(&wt, &base, true).await?` / `exec.diff(&wt, &base, false).await?`, and `git::squash(&wt, &base, &text("title"))?;` with

```rust
        exec.squash(&wt, &base, &text("title")).await?;
```

In `ci_wait`, replace `let head = git::head(&Self::wt(ctx)?)?;` with

```rust
        let head = self.executor(ctx)?.head(&Self::wt(ctx)?).await?;
```

`untouched`, `recover` and the push in `pr_draft` keep calling `git::` directly (they change in Task 10). `use crate::gates` is no longer needed in `flow.rs`; `gates::marker` moved into `LocalExecutor::restart`.

- [ ] **Step 7: Run the whole suite**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat`
Expected: `test result: ok.` with `0 failed`, including `flow::tests::stop_cancels_a_step_waiting_for_a_job_slot` and `gates::tests::host_setup_reruns_only_when_manifests_change`.

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo build -q -p dat 2>&1 | grep -c "^warning: unused import" || true`
Expected: `0` (remove any import the refactor left unused).

- [ ] **Step 8: Commit**

```bash
git add crates/dat/src/executor.rs crates/dat/src/flow.rs crates/dat/src/git.rs crates/dat/src/stack.rs crates/dat/src/main.rs
git commit -m "refactor(flow): run the issue track through an Executor

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 4: Durable op store

**Files:**
- Create: `crates/dat/src/worker/ops.rs`
- Modify: `crates/dat/src/worker/mod.rs` (`pub mod ops;`)
- Test: `crates/dat/src/worker/ops.rs` (`mod tests`)

**Interfaces:**
- Consumes: `worker::RESTARTED`, `stack::valid_key`.
- Produces:
  - `enum Status { Running, Done, Failed, Cancelled, Abandoned }`, `Status::as_str(self) -> &'static str`, `Status::terminal(self) -> bool`
  - `struct Meta { op: String, created: i64, job: Option<String>, proxy_key: Option<String> }` (agent jobs: the container `dat-<job>` and allowlist `data/proxy/allow/<proxy_key>` a restarted daemon removes)
  - `type OpResult = std::result::Result<Value, String>`
  - `OpStore::new(root: &Path) -> Result<OpStore>`; methods `create(&self, id, &Meta) -> Result<bool>`, `status(&self, id) -> Result<Option<Status>>`, `meta(&self, id) -> Result<Meta>`, `append(&self, id, &Value) -> Result<u64>`, `next_seq(&self, id) -> Result<u64>`, `reader(&self, id) -> Result<EventReader>`, `finish(&self, id, &OpResult, Status) -> Result<()>`, `result(&self, id) -> Result<Option<OpResult>>`, `touch(&self, id, now: i64) -> Result<()>`, `fail_running(&self) -> Result<Vec<(String, Meta)>>`, `cleanup(&self, now: i64) -> Result<Vec<String>>`
  - `EventReader::read_new(&mut self) -> Result<Vec<(u64, Value)>>`
  - consts `ABANDON_AFTER_SECS = 86_400`, `KEEP_SECS = 7 * 86_400`
  - files `meta.json`, `status`, `events.jsonl`, `result` (as spec §4.3 names them); `finish` writes result and status under one lock, so a cancel racing an op's own end leaves one consistent verdict
  - `cleanup` also deletes the worker's `data/jobs/<job>` of the op dirs it deletes

- [ ] **Step 1: Write the failing tests**

Create `crates/dat/src/worker/ops.rs` with only:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn meta(created: i64) -> Meta {
        Meta { op: "agent_job".into(), created, job: Some("K-1-lead-ab".into()), proxy_key: None }
    }

    #[test]
    fn ops_are_created_once_and_keep_events_in_order() {
        let tmp = tempfile::tempdir().unwrap();
        let s = OpStore::new(tmp.path()).unwrap();
        assert!(s.create("a1", &meta(100)).unwrap());
        assert!(!s.create("a1", &meta(100)).unwrap(), "a known id is not started twice");
        assert_eq!(s.status("a1").unwrap(), Some(Status::Running));
        assert_eq!(s.status("nope").unwrap(), None);
        assert_eq!(s.meta("a1").unwrap(), meta(100));
        let mut r = s.reader("a1").unwrap();
        for i in 0..3 {
            assert_eq!(s.append("a1", &json!({"line": i})).unwrap(), i);
        }
        let got = r.read_new().unwrap();
        assert_eq!(got.iter().map(|(q, _)| *q).collect::<Vec<_>>(), [0, 1, 2]);
        assert_eq!(got[2].1, json!({"line": 2}));
        assert!(r.read_new().unwrap().is_empty());
        // A new store (a restarted daemon) continues the numbering from the file.
        let s2 = OpStore::new(tmp.path()).unwrap();
        assert_eq!(s2.next_seq("a1").unwrap(), 3);
        assert_eq!(s2.append("a1", &json!({})).unwrap(), 3);
        s2.finish("a1", &Ok(json!({"x": 1})), Status::Done).unwrap();
        s2.finish("a1", &Err("late".into()), Status::Failed).unwrap();
        assert_eq!(s2.status("a1").unwrap(), Some(Status::Done), "the first verdict stays");
        assert_eq!(s2.result("a1").unwrap(), Some(Ok(json!({"x": 1}))));
    }

    #[test]
    fn a_half_written_line_waits_for_its_end() {
        let tmp = tempfile::tempdir().unwrap();
        let s = OpStore::new(tmp.path()).unwrap();
        s.create("a1", &meta(0)).unwrap();
        let mut r = s.reader("a1").unwrap();
        let events = tmp.path().join("data/worker/ops/a1/events.jsonl");
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(&events).unwrap();
        write!(f, "{{\"seq\":0,\"da").unwrap();
        assert!(r.read_new().unwrap().is_empty());
        writeln!(f, "ta\":{{\"line\":\"x\"}}}}").unwrap();
        assert_eq!(r.read_new().unwrap(), vec![(0, json!({"line": "x"}))]);
    }

    #[test]
    fn a_restart_fails_the_ops_that_were_running() {
        let tmp = tempfile::tempdir().unwrap();
        let s = OpStore::new(tmp.path()).unwrap();
        s.create("run", &meta(0)).unwrap();
        s.create("done", &meta(0)).unwrap();
        s.finish("done", &Ok(json!(null)), Status::Done).unwrap();
        let failed = s.fail_running().unwrap();
        assert_eq!(failed, vec![("run".to_string(), meta(0))]);
        assert_eq!(s.status("run").unwrap(), Some(Status::Failed));
        assert_eq!(s.result("run").unwrap(), Some(Err(crate::worker::RESTARTED.to_string())));
        assert_eq!(s.status("done").unwrap(), Some(Status::Done));
    }

    #[test]
    fn cleanup_abandons_unfollowed_ops_and_deletes_old_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let s = OpStore::new(tmp.path()).unwrap();
        let now = 10_000_000;
        s.create("old", &meta(now - KEEP_SECS - 1)).unwrap();
        std::fs::create_dir_all(tmp.path().join("data/jobs/K-1-lead-ab")).unwrap();
        s.create("stale", &meta(now - ABANDON_AFTER_SECS - 1)).unwrap();
        s.create("watched", &meta(now - ABANDON_AFTER_SECS - 1)).unwrap();
        s.touch("watched", now - 60).unwrap();
        s.create("fresh", &meta(now)).unwrap();
        assert_eq!(s.cleanup(now).unwrap(), ["stale"]);
        assert_eq!(s.status("old").unwrap(), None, "op dirs older than 7 days are deleted");
        assert!(!tmp.path().join("data/jobs/K-1-lead-ab").exists(), "with the job dir of their transcript");
        assert_eq!(s.status("watched").unwrap(), Some(Status::Running));
    }

    #[test]
    fn op_ids_are_plain_file_names() {
        let tmp = tempfile::tempdir().unwrap();
        let s = OpStore::new(tmp.path()).unwrap();
        assert!(s.create("../escape", &meta(0)).is_err());
        assert!(s.create("a/b", &meta(0)).is_err());
    }
}
```

Add `pub mod ops;` to `crates/dat/src/worker/mod.rs` after `pub mod proto;`.

- [ ] **Step 2: Run the tests to verify they fail**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat worker::ops`
Expected: compile errors: `cannot find type `OpStore``.

- [ ] **Step 3: Write the store**

Put this above the tests:

```rust
//! Durable ops on a worker (spec §4.3): `data/worker/ops/<id>/` holds `meta.json` (op name,
//! creation time, job id), `status`, `events.jsonl` (`{"seq":n,"data":…}` lines) and
//! `result`. Op arguments are never stored, so tokens and file contents stay in memory.

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// A running op no client followed for this long is cancelled and marked abandoned.
pub const ABANDON_AFTER_SECS: i64 = 86_400;
/// Op dirs older than this are deleted.
pub const KEEP_SECS: i64 = 7 * 86_400;

pub type OpResult = std::result::Result<Value, String>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Running,
    Done,
    Failed,
    Cancelled,
    Abandoned,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Running => "running",
            Status::Done => "done",
            Status::Failed => "failed",
            Status::Cancelled => "cancelled",
            Status::Abandoned => "abandoned",
        }
    }

    fn parse(s: &str) -> Option<Status> {
        [Status::Running, Status::Done, Status::Failed, Status::Cancelled, Status::Abandoned]
            .into_iter()
            .find(|st| st.as_str() == s.trim())
    }

    pub fn terminal(self) -> bool {
        self != Status::Running
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Meta {
    pub op: String,
    pub created: i64,
    /// Agent jobs: the job id, whose container `dat-<job>` a restarted daemon removes.
    #[serde(default)]
    pub job: Option<String>,
    /// Agent jobs: the proxy key, whose allowlist file a restarted daemon removes.
    #[serde(default)]
    pub proxy_key: Option<String>,
}

pub struct OpStore {
    root: PathBuf,
    dir: PathBuf,
    /// Next seq per op, so appends don't count lines every time.
    next: Mutex<HashMap<String, u64>>,
    /// Held while a verdict (result, then status) is written.
    verdict: Mutex<()>,
}

/// Reads the events appended since the last call; a half-written last line waits.
pub struct EventReader {
    file: std::io::BufReader<std::fs::File>,
    partial: String,
}

impl EventReader {
    pub fn read_new(&mut self) -> Result<Vec<(u64, Value)>> {
        let mut out = vec![];
        loop {
            let mut line = String::new();
            if self.file.read_line(&mut line)? == 0 {
                return Ok(out);
            }
            if !line.ends_with('\n') {
                self.partial.push_str(&line);
                return Ok(out);
            }
            let full = std::mem::take(&mut self.partial) + &line;
            let v: Value = serde_json::from_str(full.trim()).context("op event")?;
            out.push((v["seq"].as_u64().context("op event without seq")?, v["data"].clone()));
        }
    }
}

fn write_atomic(path: &Path, text: &str) -> Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

impl OpStore {
    pub fn new(root: &Path) -> Result<Self> {
        let dir = root.join("data/worker/ops");
        std::fs::create_dir_all(&dir).with_context(|| dir.display().to_string())?;
        Ok(Self { root: root.to_path_buf(), dir, next: Mutex::new(HashMap::new()), verdict: Mutex::new(()) })
    }

    fn path(&self, id: &str) -> Result<PathBuf> {
        ensure!(crate::stack::valid_key(id), "invalid op id {id:?}");
        Ok(self.dir.join(id))
    }

    /// False when `id` already exists: the caller answers with its state instead (dedupe).
    pub fn create(&self, id: &str, meta: &Meta) -> Result<bool> {
        let p = self.path(id)?;
        match std::fs::create_dir(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
            Err(e) => return Err(e).with_context(|| p.display().to_string()),
        }
        std::fs::write(p.join("meta.json"), serde_json::to_string(meta)?)?;
        std::fs::write(p.join("events.jsonl"), "")?;
        write_atomic(&p.join("status"), Status::Running.as_str())?;
        self.next.lock().unwrap().insert(id.into(), 0);
        Ok(true)
    }

    pub fn status(&self, id: &str) -> Result<Option<Status>> {
        let p = self.path(id)?;
        if !p.is_dir() {
            return Ok(None);
        }
        // A dir whose status isn't written yet is being created: running.
        Ok(Some(std::fs::read_to_string(p.join("status")).ok().and_then(|s| Status::parse(&s)).unwrap_or(Status::Running)))
    }

    pub fn meta(&self, id: &str) -> Result<Meta> {
        Ok(serde_json::from_str(&std::fs::read_to_string(self.path(id)?.join("meta.json"))?)?)
    }

    pub fn next_seq(&self, id: &str) -> Result<u64> {
        if let Some(n) = self.next.lock().unwrap().get(id) {
            return Ok(*n);
        }
        let text = std::fs::read_to_string(self.path(id)?.join("events.jsonl")).unwrap_or_default();
        Ok(text.lines().count() as u64)
    }

    /// Appends one event and returns its seq.
    pub fn append(&self, id: &str, data: &Value) -> Result<u64> {
        let p = self.path(id)?.join("events.jsonl");
        let mut next = self.next.lock().unwrap();
        let seq = match next.get(id) {
            Some(n) => *n,
            None => std::fs::read_to_string(&p).unwrap_or_default().lines().count() as u64,
        };
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).with_context(|| p.display().to_string())?;
        f.write_all(format!("{}\n", json!({"seq": seq, "data": data})).as_bytes())?;
        next.insert(id.into(), seq + 1);
        Ok(seq)
    }

    pub fn reader(&self, id: &str) -> Result<EventReader> {
        let f = std::fs::File::open(self.path(id)?.join("events.jsonl"))?;
        Ok(EventReader { file: std::io::BufReader::new(f), partial: String::new() })
    }

    /// Writes the result, then the status (a terminal status means the result is there).
    /// An op that already has a verdict keeps it; the check and both writes happen under one
    /// lock, so a cancel racing the op's own end can't mix their files.
    pub fn finish(&self, id: &str, result: &OpResult, status: Status) -> Result<()> {
        let _one = self.verdict.lock().unwrap();
        if self.status(id)?.is_some_and(Status::terminal) {
            return Ok(());
        }
        let p = self.path(id)?;
        let v = match result {
            Ok(v) => json!({"ok": v}),
            Err(e) => json!({"err": e}),
        };
        write_atomic(&p.join("result"), &v.to_string())?;
        write_atomic(&p.join("status"), status.as_str())?;
        self.next.lock().unwrap().remove(id);
        Ok(())
    }

    pub fn result(&self, id: &str) -> Result<Option<OpResult>> {
        let Ok(text) = std::fs::read_to_string(self.path(id)?.join("result")) else { return Ok(None) };
        let v: Value = serde_json::from_str(&text)?;
        Ok(Some(match v.get("err").and_then(Value::as_str) {
            Some(e) => Err(e.to_string()),
            None => Ok(v["ok"].clone()),
        }))
    }

    /// A client followed the op at `now` (unix seconds).
    pub fn touch(&self, id: &str, now: i64) -> Result<()> {
        Ok(std::fs::write(self.path(id)?.join("followed"), now.to_string())?)
    }

    fn ids(&self) -> Result<Vec<String>> {
        let mut ids: Vec<String> = std::fs::read_dir(&self.dir)?
            .flatten()
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|id| crate::stack::valid_key(id))
            .collect();
        ids.sort();
        Ok(ids)
    }

    /// Daemon startup: ops still marked running died with the old process (spec §4.3).
    pub fn fail_running(&self) -> Result<Vec<(String, Meta)>> {
        let mut failed = vec![];
        for id in self.ids()? {
            if self.status(&id)? == Some(Status::Running) {
                self.finish(&id, &Err(crate::worker::RESTARTED.into()), Status::Failed)?;
                failed.push((id.clone(), self.meta(&id)?));
            }
        }
        Ok(failed)
    }

    /// Deletes op dirs older than `KEEP_SECS`; returns running ops nobody followed for
    /// `ABANDON_AFTER_SECS`, for the daemon to cancel and mark abandoned.
    pub fn cleanup(&self, now: i64) -> Result<Vec<String>> {
        let mut abandoned = vec![];
        for id in self.ids()? {
            let Ok(meta) = self.meta(&id) else { continue };
            if now - meta.created > KEEP_SECS {
                let _ = std::fs::remove_dir_all(self.path(&id)?);
                if let Some(job) = meta.job.filter(|j| crate::stack::valid_key(j)) {
                    let _ = std::fs::remove_dir_all(self.root.join("data/jobs").join(job));
                }
                continue;
            }
            let followed = std::fs::read_to_string(self.path(&id)?.join("followed")).ok()
                .and_then(|s| s.trim().parse::<i64>().ok())
                .unwrap_or(meta.created);
            if self.status(&id)? == Some(Status::Running) && now - followed > ABANDON_AFTER_SECS {
                abandoned.push(id);
            }
        }
        Ok(abandoned)
    }
}
```

- [ ] **Step 4: Run the tests to verify they pass**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat worker::ops`
Expected: `test result: ok. 5 passed`.

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat`
Expected: `test result: ok.` with `0 failed`.

- [ ] **Step 5: Commit**

```bash
git add crates/dat/src/worker
git commit -m "feat(worker): durable op store with seq-numbered events

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---
### Task 5: Worker daemon (in-process): sessions, start/follow/cancel/ping, trust boundary

**Files:**
- Create: `crates/dat/src/worker/daemon.rs`, `crates/dat/src/worker/testing.rs`
- Modify: `crates/dat/src/worker/mod.rs`
- Test: `crates/dat/src/worker/daemon.rs` (`mod tests`)

**Interfaces:**
- Consumes: `proto::{Msg, encode, decode, write_msg, VERSION}`, `ops::{OpStore, Meta, Status, OpResult}`, `executor::{Executor, JobSpec, GateSpec, GateKind, GitOp, WorktreeSpec}`, `runner::{check_workspace, redact}`, `git::{valid_sha, check_branch}`.
- Produces:
  - `daemon::socket_path(root: &Path) -> PathBuf` (`<root>/data/worker/daemon.sock`)
  - `daemon::spawn(root: &Path, name: &str, exec: Arc<dyn Executor>, relay_exe: PathBuf) -> Result<Handle>`
  - `struct Handle { pub daemon: Arc<Daemon>, pub restarted: Vec<(String, Meta)>, .. }`, `Handle::kill(self)`
  - `Daemon::abandon(&self, id: &str) -> Result<()>`, `Daemon::emit(&self, id: &str, data: Value) -> Result<()>`, `pub(crate) ops: OpStore`
  - `pub(crate) struct Session { pub id: u64, pub client: String, pub tx: mpsc::Sender<Msg> }`, `const OUT_CAP: usize = 256` (each connection's outgoing queue; producers wait when it is full)
  - Each session has a reader task and a writer task; neither ever waits on the other.
  - Op names and args: `agent_job` (JobSpec → Outcome), `gate` (`{spec, kind}` → Vec<GateResult>), `git` (`{wt, op}` → GitOut), `prepare_worktree` (WorktreeSpec → path), `restart` (`{wt, branch, base}`), `forget`/`sweep`/`teardown` (`{key}`), `reap` (`{keep}` → Reaped). Events: `{"line": …}` (token blanked) for agent jobs, `{"box": kind, "data": …}` for box events.
  - Trust boundary, checked before the executor runs: worktrees under `<root>/data/worktrees`, keys `stack::valid_key`, revisions `git::valid_sha`, branches `git::check_branch`, workspace sub-paths `runner::check_workspace`, `JobSpec.refs` empty, no `setup_host`.
  - Box owners: a `gate` records the laptop's client id in `<root>/data/worker/owners/<key>`; `reap` from client C keeps every box another client owns.
  - `worker::testing::{agent(), fake_job(lines, gap_ms) -> JobSpec, FakeExecutor, Client}` (test-only). `FakeExecutor::reap` echoes the `keep` it was given in `Reaped::removed`, so tests can see what the daemon passed.

- [ ] **Step 1: Add the test doubles**

In `crates/dat/src/worker/mod.rs` add after `pub mod ops;`:

```rust
pub mod daemon;
#[cfg(test)]
pub(crate) mod testing;
```

Create `crates/dat/src/worker/testing.rs`:

```rust
//! Test doubles for the worker code: an executor that needs no Docker or Claude, and a raw
//! protocol client.

use crate::config::{Agent, Workspace};
use crate::executor::{BoxFut, Executor, FetchSpec, GateKind, GateSpec, GitOp, GitOut, JobSpec, LineSink, Reaped, SyncSpec, WorktreeSpec};
use crate::gates::GateResult;
use crate::runner::Outcome;
use crate::worker::proto::{self, Msg};
use anyhow::bail;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

pub(crate) fn agent() -> Agent {
    Agent {
        subagents: false, role: "lead".into(), image: "dat/agent-base".into(), model: "haiku".into(),
        prompt: "p.md".into(), tools: vec![], workspace: Workspace { mode: "none".into(), ..Default::default() },
        egress: vec![], timeout_secs: 60, max_turns: 5, output_schema: "s.json".into(),
    }
}

/// A job for `FakeExecutor`: prints `lines`, `gap_ms` apart, then returns `{"status":"done"}`.
/// With `input.print_env = true` it first prints its token, as a careless agent would.
pub(crate) fn fake_job(lines: &[&str], gap_ms: u64) -> JobSpec {
    JobSpec {
        id: "job-1".into(), agent: agent(), prompt: "p".into(), schema: "{}".into(),
        input: json!({"lines": lines, "gap_ms": gap_ms, "output": {"status": "done"}}), worktree: None,
        token: ("CLAUDE_CODE_OAUTH_TOKEN".into(), "sekrit-token".into()), proxy_key: "k".into(), refs: vec![],
    }
}

/// Agent jobs from `fake_job` inputs, a gate that reports one box event, canned git, and a
/// reap that echoes its `keep`.
pub(crate) struct FakeExecutor;

impl Executor for FakeExecutor {
    fn worker(&self) -> Option<&str> {
        None
    }

    fn sync_code<'a>(&'a self, _spec: &'a SyncSpec) -> BoxFut<'a, ()> {
        Box::pin(async { bail!("fake executor: no code sync") })
    }

    fn fetch_commits<'a>(&'a self, _spec: &'a FetchSpec) -> BoxFut<'a, Option<String>> {
        Box::pin(async { bail!("fake executor: no fetch-back") })
    }

    fn prepare_worktree<'a>(&'a self, spec: &'a WorktreeSpec) -> BoxFut<'a, PathBuf> {
        Box::pin(async move { Ok(PathBuf::from("/fake/worktrees").join(&spec.key)) })
    }

    fn restart<'a>(&'a self, _wt: &'a Path, _branch: &'a str, _base: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn forget<'a>(&'a self, _key: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn agent_job<'a>(&'a self, spec: JobSpec, _op: &'a str, on_line: LineSink<'a>) -> BoxFut<'a, Outcome> {
        Box::pin(async move {
            if spec.input["print_env"] == true {
                let env = format!("{}={}", spec.token.0, spec.token.1);
                on_line(&env, &dat_core::stream::parse_line(&env));
            }
            let gap = spec.input["gap_ms"].as_u64().unwrap_or(0);
            for line in spec.input["lines"].as_array().cloned().unwrap_or_default() {
                let line = line.as_str().unwrap_or_default().to_string();
                on_line(&line, &dat_core::stream::parse_line(&line));
                tokio::time::sleep(Duration::from_millis(gap)).await;
            }
            Ok(Outcome { output: Some(spec.input["output"].clone()), ..Default::default() })
        })
    }

    fn resume_job<'a>(&'a self, _op: &'a str, _job: &'a str, _on_line: LineSink<'a>) -> BoxFut<'a, Outcome> {
        Box::pin(async { bail!("fake executor: nothing to resume") })
    }

    fn cancel<'a>(&'a self, _op: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn gate<'a>(&'a self, _spec: &'a GateSpec, kind: GateKind, sink: crate::stack::Sink) -> BoxFut<'a, Vec<GateResult>> {
        Box::pin(async move {
            sink("box_up", json!({"waited_secs": 0}));
            Ok(vec![GateResult { name: format!("{kind:?}").to_lowercase(), ok: true, output: String::new() }])
        })
    }

    fn git<'a>(&'a self, _wt: &'a Path, op: GitOp) -> BoxFut<'a, GitOut> {
        Box::pin(async move {
            Ok(match op {
                GitOp::Head => GitOut::Text("f00d".into()),
                GitOp::Diff { .. } => GitOut::Text("diff".into()),
                GitOp::ChangedFiles { .. } => GitOut::Files(vec![]),
                GitOp::CommitAll { .. } => GitOut::Commit(Some("c0ffee".into())),
                GitOp::ResetTo { .. } | GitOp::Squash { .. } => GitOut::Done,
            })
        })
    }

    fn sweep<'a>(&'a self, _key: &'a str, _sink: crate::stack::Sink) -> BoxFut<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn teardown<'a>(&'a self, _key: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn reap<'a>(&'a self, keep: Vec<String>) -> BoxFut<'a, Reaped> {
        Box::pin(async move { Ok(Reaped { removed: keep, failed: vec![] }) })
    }
}

/// Speaks the protocol line by line, for daemon tests.
pub(crate) struct Client {
    lines: Lines<BufReader<OwnedReadHalf>>,
    w: OwnedWriteHalf,
}

impl Client {
    pub async fn connect(sock: &Path) -> Client {
        let (r, w) = tokio::net::UnixStream::connect(sock).await.unwrap().into_split();
        Client { lines: BufReader::new(r).lines(), w }
    }

    pub async fn hello_as(sock: &Path, client: &str) -> Client {
        let mut c = Self::connect(sock).await;
        c.send(&Msg::Hello { version: proto::VERSION, client: client.into() }).await;
        assert!(matches!(c.recv().await, Some(Msg::Ok(_))));
        c
    }

    pub async fn hello(sock: &Path) -> Client {
        Self::hello_as(sock, "test").await
    }

    pub async fn send(&mut self, m: &Msg) {
        proto::write_msg(&mut self.w, m).await.unwrap();
    }

    /// The next message, or `None` once the daemon closed the connection.
    pub async fn recv(&mut self) -> Option<Msg> {
        let line = tokio::time::timeout(Duration::from_secs(20), self.lines.next_line()).await.expect("no message within 20 s").unwrap();
        line.map(|l| proto::decode(&l).unwrap())
    }

    /// Events of `id` until its result.
    pub async fn follow_to_end(&mut self, id: &str) -> (Vec<(u64, Value)>, Result<Value, String>) {
        let mut events = vec![];
        loop {
            match self.recv().await {
                Some(Msg::Event { id: e, seq, data }) if e == id => events.push((seq, data)),
                Some(Msg::Result { id: r, ok, err }) if r == id => {
                    return (events, match err { Some(e) => Err(e), None => Ok(ok.unwrap_or(Value::Null)) });
                }
                Some(_) => {}
                None => panic!("connection closed before the result of {id}"),
            }
        }
    }

    /// Starts `op` as `id` and follows it to its result.
    pub async fn run(&mut self, id: &str, op: &str, args: Value) -> Result<Value, String> {
        self.send(&Msg::Start { id: id.into(), op: op.into(), args }).await;
        self.send(&Msg::Follow { id: id.into(), from_seq: 0 }).await;
        self.follow_to_end(id).await.1
    }
}
```

- [ ] **Step 2: Write the failing tests**

Create `crates/dat/src/worker/daemon.rs` with only:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::testing::{fake_job, Client, FakeExecutor};

    async fn up(root: &Path) -> Handle {
        spawn(root, "test-worker", Arc::new(FakeExecutor), PathBuf::from("/nonexistent/dat")).await.unwrap()
    }

    fn start(id: &str, op: &str, args: Value) -> Msg {
        Msg::Start { id: id.into(), op: op.into(), args }
    }

    #[tokio::test]
    async fn handshake_and_ping() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let mut c = Client::connect(&socket_path(tmp.path())).await;
        c.send(&Msg::Hello { version: proto::VERSION, client: "t".into() }).await;
        assert_eq!(c.recv().await, Some(Msg::Ok(json!({"version": proto::VERSION, "worker": "test-worker"}))));
        c.send(&Msg::Ping(3)).await;
        assert_eq!(c.recv().await, Some(Msg::Pong(3)));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(socket_path(tmp.path())).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[tokio::test]
    async fn another_version_gets_this_version_and_a_closed_connection() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let mut c = Client::connect(&socket_path(tmp.path())).await;
        c.send(&Msg::Hello { version: 99, client: "t".into() }).await;
        assert_eq!(c.recv().await, Some(Msg::Ok(json!({"version": proto::VERSION, "worker": "test-worker"}))));
        assert_eq!(c.recv().await, None);
    }

    #[tokio::test]
    async fn start_is_idempotent_and_follow_resumes_from_a_seq() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        let args = serde_json::to_value(fake_job(&["l0", "l1", "l2", "l3", "l4"], 0)).unwrap();
        c.send(&start("a1", "agent_job", args.clone())).await;
        assert!(matches!(c.recv().await, Some(Msg::Started { status, .. }) if status == "running" || status == "done"));
        c.send(&Msg::Follow { id: "a1".into(), from_seq: 0 }).await;
        let (events, result) = c.follow_to_end("a1").await;
        assert_eq!(events, (0..5).map(|i| (i, json!({"line": format!("l{i}")}))).collect::<Vec<_>>());
        assert_eq!(result.unwrap()["output"], json!({"status": "done"}));
        c.send(&start("a1", "agent_job", args)).await;
        assert_eq!(c.recv().await, Some(Msg::Started { id: "a1".into(), status: "done".into(), seq: 5 }));
        c.send(&Msg::Follow { id: "a1".into(), from_seq: 3 }).await;
        let (events, _) = c.follow_to_end("a1").await;
        assert_eq!(events.iter().map(|(s, _)| *s).collect::<Vec<_>>(), [3, 4]);
    }

    #[tokio::test]
    async fn cancel_stops_a_running_op() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        c.send(&start("a2", "agent_job", serde_json::to_value(fake_job(&["x"; 50], 200)).unwrap())).await;
        c.recv().await;
        c.send(&Msg::Cancel { id: "a2".into() }).await;
        c.send(&Msg::Follow { id: "a2".into(), from_seq: 0 }).await;
        let (_, result) = c.follow_to_end("a2").await;
        assert_eq!(result, Err("cancelled".into()));
        assert_eq!(d.daemon.ops.status("a2").unwrap(), Some(Status::Cancelled));
    }

    #[tokio::test]
    async fn a_restarted_daemon_fails_the_ops_it_lost() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        c.send(&start("a3", "agent_job", serde_json::to_value(fake_job(&["x"; 20], 200)).unwrap())).await;
        c.recv().await;
        d.kill();
        let d2 = up(tmp.path()).await;
        assert_eq!(d2.restarted.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["a3"]);
        let meta = &d2.restarted[0].1;
        assert_eq!((meta.job.as_deref(), meta.proxy_key.as_deref()), (Some("job-1"), Some("k")), "what the restart must clean up");
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        c.send(&Msg::Follow { id: "a3".into(), from_seq: 0 }).await;
        let (_, result) = c.follow_to_end("a3").await;
        assert!(result.unwrap_err().starts_with("WorkerRestarted"));
    }

    #[tokio::test]
    async fn tokens_never_reach_the_op_dir_or_the_laptop() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        let mut job = fake_job(&["x"], 0);
        job.input["print_env"] = json!(true);
        c.send(&start("a4", "agent_job", serde_json::to_value(job).unwrap())).await;
        c.send(&Msg::Follow { id: "a4".into(), from_seq: 0 }).await;
        let (events, _) = c.follow_to_end("a4").await;
        assert_eq!(events[0].1, json!({"line": "CLAUDE_CODE_OAUTH_TOKEN=<redacted>"}));
        let dir = tmp.path().join("data/worker/ops/a4");
        for f in std::fs::read_dir(&dir).unwrap().flatten() {
            let text = std::fs::read_to_string(f.path()).unwrap();
            assert!(!text.contains("sekrit-token"), "{} holds the token", f.path().display());
        }
    }

    #[tokio::test]
    async fn the_worker_guards_its_own_trust_boundary() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let wt = tmp.path().join("data/worktrees/K-1");
        std::fs::create_dir_all(&wt).unwrap();
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        let err = |r: Result<Value, String>| r.unwrap_err();
        assert_eq!(err(c.run("b1", "bogus", json!({})).await), "unknown op bogus");
        assert!(err(c.run("b2", "git", json!({"wt": "/etc", "op": "head"})).await).contains("is not a worktree of this worker"));
        assert!(err(c.run("b3", "git", json!({"wt": wt, "op": {"diff": {"base": "--output=/tmp/x", "stat": false}}})).await).contains("not a commit id"));
        assert!(err(c.run("b4", "prepare_worktree", json!({"key": "K-1", "repo_name": "calc", "branch": "-x", "start": "a".repeat(40)})).await).contains("branch"));
        assert!(err(c.run("b5", "restart", json!({"wt": wt, "branch": "dat-K-1", "base": "main"})).await).contains("not a commit id"));
        let repo: crate::profile::Repo = serde_yaml::from_str("vcs: local\ncommands: {setup_host: npm ci}").unwrap();
        let gate = json!({"spec": {"key": "K-1", "repo_name": "web", "repo": repo, "wt": wt, "base_sha": null, "managed": true}, "kind": "setup"});
        assert!(err(c.run("b6", "gate", gate).await).contains("setup_host"));
        let mut job = fake_job(&["x"], 0);
        job.refs = vec![("ui".into(), "/src/ui.git".into())];
        assert!(err(c.run("b7", "agent_job", serde_json::to_value(&job).unwrap()).await).contains("/refs"));
        let mut job = fake_job(&["x"], 0);
        job.worktree = Some(wt.clone());
        job.agent.workspace.readonly = vec!["../../etc".into()];
        assert!(err(c.run("b8", "agent_job", serde_json::to_value(&job).unwrap()).await).contains("without `..`"));
        let mut job = fake_job(&["x"], 0);
        job.id = "../../escape".into();
        assert!(err(c.run("b9", "agent_job", serde_json::to_value(&job).unwrap()).await).contains("invalid box key"));
        let mut job = fake_job(&["x"], 0);
        job.proxy_key = "../allow".into();
        assert!(err(c.run("b10", "agent_job", serde_json::to_value(&job).unwrap()).await).contains("invalid box key"));
        assert!(!tmp.path().join("escape").exists(), "a job id must not create directories outside data/jobs");
    }

    #[tokio::test]
    async fn reaping_spares_the_boxes_of_other_laptops() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let sock = socket_path(tmp.path());
        let gate = |key: &str| {
            let repo: crate::profile::Repo = serde_yaml::from_str("vcs: local").unwrap();
            json!({"spec": {"key": key, "repo_name": "calc", "repo": repo, "wt": tmp.path().join("data/worktrees").join(key),
                "base_sha": null, "managed": true}, "kind": "tests"})
        };
        let (mut a, mut b) = (Client::hello_as(&sock, "laptop-a").await, Client::hello_as(&sock, "laptop-b").await);
        a.run("g1", "gate", gate("K-A")).await.unwrap();
        b.run("g2", "gate", gate("K-B")).await.unwrap();
        let reaped = a.run("r1", "reap", json!({"keep": ["K-X"]})).await.unwrap();
        assert_eq!(reaped["removed"], json!(["K-B", "K-X"]), "laptop-a's reap keeps laptop-b's box");
    }
}
```

- [ ] **Step 3: Run the tests to verify they fail**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat worker::daemon`
Expected: compile errors: `cannot find function `spawn``, `cannot find type `Handle``.

- [ ] **Step 4: Write the daemon**

Put this above the tests in `crates/dat/src/worker/daemon.rs`:

```rust
//! `dat worker daemon` (spec §4.1): owns the work on a worker. Listens on
//! `data/worker/daemon.sock` (0600, in a 0700 dir); each connection is a laptop session with a
//! reader task and a writer task. Ops run in their own tasks, so a dropped connection costs
//! nothing: the laptop follows them again after reconnecting. One daemon serves every laptop;
//! op ids are random, so laptops don't see each other's ops, and each reaps only its own boxes.
//! Everything an op gets from a laptop is checked here before the executor sees it.

use super::ops::{Meta, OpResult, OpStore, Status};
use super::proto::{self, Msg};
use crate::executor::{Executor, GateKind, GateSpec, GitOp, JobSpec, WorktreeSpec};
use anyhow::{bail, ensure, Context, Result};
use dat_core::stream::Signal;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, watch};
use tokio::task::{AbortHandle, JoinHandle};

/// Messages queued for one connection; producers (followers, tunnel pumps) wait when it's full.
pub const OUT_CAP: usize = 256;

pub fn socket_path(root: &Path) -> PathBuf {
    root.join("data/worker/daemon.sock")
}

/// One laptop connection: who it is and where its messages go.
#[derive(Clone)]
pub(crate) struct Session {
    pub id: u64,
    /// The laptop's id from `hello`: boxes it starts are its own.
    pub client: String,
    pub tx: mpsc::Sender<Msg>,
}

impl Session {
    async fn send(&self, m: Msg) {
        let _ = self.tx.send(m).await;
    }
}

/// An op running in this process: followers wait on `notify` (the next seq, or `u64::MAX` once
/// it ended).
struct Live {
    notify: watch::Sender<u64>,
    task: AbortHandle,
}

pub struct Daemon {
    pub root: PathBuf,
    name: String,
    exec: Arc<dyn Executor>,
    pub(crate) ops: OpStore,
    /// `dat` binary git runs as the tunnel relay (code sync).
    relay_exe: PathBuf,
    live: Mutex<HashMap<String, Live>>,
    /// Session id → its reader and writer tasks.
    sessions: Mutex<HashMap<u64, Vec<AbortHandle>>>,
    next_session: AtomicU64,
}

pub struct Handle {
    pub daemon: Arc<Daemon>,
    accept: JoinHandle<()>,
    /// Ops the previous daemon left running, now failed with `WorkerRestarted`.
    pub restarted: Vec<(String, Meta)>,
}

impl Handle {
    /// Stops like SIGKILL would: no more connections, sessions dropped, op tasks aborted,
    /// nothing written. A daemon spawned on the same root afterwards fails those ops.
    pub fn kill(self) {
        self.accept.abort();
        for (_, tasks) in self.daemon.sessions.lock().unwrap().drain() {
            tasks.iter().for_each(AbortHandle::abort);
        }
        for (_, l) in self.daemon.live.lock().unwrap().drain() {
            l.task.abort();
        }
    }
}

/// Starts serving `root` in this process. Ops the previous daemon left running are failed.
pub async fn spawn(root: &Path, name: &str, exec: Arc<dyn Executor>, relay_exe: PathBuf) -> Result<Handle> {
    use std::os::unix::fs::PermissionsExt;
    let dir = root.join("data/worker");
    std::fs::create_dir_all(&dir)?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    let ops = OpStore::new(root)?;
    let restarted = ops.fail_running()?;
    let sock = socket_path(root);
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).with_context(|| format!("listen on {}", sock.display()))?;
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))?;
    let daemon = Arc::new(Daemon {
        root: root.to_path_buf(), name: name.into(), exec, ops, relay_exe,
        live: Mutex::new(HashMap::new()), sessions: Mutex::new(HashMap::new()), next_session: AtomicU64::new(1),
    });
    let d = daemon.clone();
    let accept = tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => d.clone().open_session(stream),
                Err(e) => {
                    eprintln!("worker daemon: accept: {e}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    });
    Ok(Handle { daemon, accept, restarted })
}

#[derive(Deserialize)]
struct GateArgs {
    spec: GateSpec,
    kind: GateKind,
}

#[derive(Deserialize)]
struct GitArgs {
    wt: PathBuf,
    op: GitOp,
}

#[derive(Deserialize)]
struct RestartArgs {
    wt: PathBuf,
    branch: String,
    base: String,
}

#[derive(Deserialize)]
struct KeyArgs {
    key: String,
}

#[derive(Deserialize)]
struct ReapArgs {
    keep: Vec<String>,
}

fn args<T: serde::de::DeserializeOwned>(op: &str, v: Value) -> Result<T> {
    serde_json::from_value(v).with_context(|| format!("{op}: bad arguments"))
}

fn commit_id(rev: &str) -> Result<()> {
    ensure!(crate::git::valid_sha(rev), "{rev:?} is not a commit id");
    Ok(())
}

impl Daemon {
    fn open_session(self: Arc<Self>, stream: UnixStream) {
        let id = self.next_session.fetch_add(1, Ordering::SeqCst);
        let this = self.clone();
        let task = tokio::spawn(async move {
            if let Err(e) = this.clone().session(id, stream).await {
                eprintln!("worker daemon: session {id}: {e:#}");
            }
            this.end_session(id);
        });
        self.sessions.lock().unwrap().entry(id).or_default().push(task.abort_handle());
    }

    fn end_session(&self, id: u64) {
        if let Some(tasks) = self.sessions.lock().unwrap().remove(&id) {
            tasks.iter().for_each(AbortHandle::abort); // the writer goes with the reader
        }
    }

    async fn session(self: Arc<Self>, sid: u64, stream: UnixStream) -> Result<()> {
        let (r, mut w) = stream.into_split();
        let mut r = BufReader::new(r);
        let mut first = String::new();
        if r.read_line(&mut first).await? == 0 {
            return Ok(());
        }
        match proto::decode(&first)? {
            Msg::Hello { version, client } => {
                proto::write_msg(&mut w, &Msg::Ok(json!({"version": proto::VERSION, "worker": self.name}))).await?;
                if version != proto::VERSION {
                    return Ok(()); // the laptop reports "update dat on <worker>"
                }
                self.rpc_loop(sid, client, r, w).await
            }
            other => bail!("expected hello, got {other:?}"),
        }
    }

    /// Reads and dispatches; a separate writer task drains the session's queue, so a slow
    /// socket never blocks the reader and the reader never blocks the writer.
    async fn rpc_loop(self: Arc<Self>, sid: u64, client: String, r: BufReader<OwnedReadHalf>, mut w: OwnedWriteHalf) -> Result<()> {
        let (tx, mut rx) = mpsc::channel::<Msg>(OUT_CAP);
        let writer = tokio::spawn(async move {
            while let Some(m) = rx.recv().await {
                if proto::write_msg(&mut w, &m).await.is_err() {
                    return;
                }
            }
        });
        self.sessions.lock().unwrap().entry(sid).or_default().push(writer.abort_handle());
        let me = Session { id: sid, client, tx };
        let mut lines = r.lines();
        while let Some(line) = lines.next_line().await? {
            match proto::decode(&line) {
                Ok(msg) => self.handle(&me, msg).await,
                Err(e) => me.send(Msg::Error(format!("{e:#}"))).await,
            }
        }
        Ok(())
    }

    async fn handle(self: &Arc<Self>, me: &Session, msg: Msg) {
        match msg {
            Msg::Start { id, op, args } => {
                let reply = self.start(me, id, op, args);
                me.send(reply).await;
            }
            Msg::Follow { id, from_seq } => {
                tokio::spawn(self.clone().follow(id, from_seq, me.tx.clone()));
            }
            Msg::Cancel { id } => {
                if let Err(e) = self.cancel(&id) {
                    me.send(Msg::Error(format!("cancel {id}: {e:#}"))).await;
                }
            }
            Msg::Ping(n) => me.send(Msg::Pong(n)).await,
            other => me.send(Msg::Error(format!("unexpected message {other:?}"))).await,
        }
    }

    /// Starts `op` unless `id` is known; either way answers with the op's state.
    fn start(self: &Arc<Self>, me: &Session, id: String, op: String, args: Value) -> Msg {
        let (job, proxy_key) = match op.as_str() {
            "agent_job" => (args["id"].as_str().map(String::from), args["proxy_key"].as_str().map(String::from)),
            _ => (None, None),
        };
        let meta = Meta { op: op.clone(), created: crate::db::now(), job, proxy_key };
        match self.ops.create(&id, &meta) {
            Err(e) => return Msg::Started { id, status: format!("error: {e:#}"), seq: 0 },
            Ok(false) => return self.started(&id),
            Ok(true) => {}
        }
        let (notify, _) = watch::channel(0u64);
        let mut live = self.live.lock().unwrap();
        let (this, owner, task_id) = (self.clone(), me.clone(), id.clone());
        let task = tokio::spawn(async move {
            let result: OpResult = this.clone().run_op(task_id.clone(), op, args, owner).await.map_err(|e| format!("{e:#}"));
            let status = if result.is_ok() { Status::Done } else { Status::Failed };
            if let Err(e) = this.ops.finish(&task_id, &result, status) {
                eprintln!("worker daemon: op {task_id}: {e:#}");
            }
            if let Some(l) = this.live.lock().unwrap().remove(&task_id) {
                l.notify.send_replace(u64::MAX);
            }
        });
        live.insert(id.clone(), Live { notify, task: task.abort_handle() });
        drop(live);
        self.started(&id)
    }

    fn started(&self, id: &str) -> Msg {
        let status = match self.ops.status(id) {
            Ok(Some(s)) => s.as_str().to_string(),
            Ok(None) => "error: unknown op".into(),
            Err(e) => format!("error: {e:#}"),
        };
        Msg::Started { id: id.into(), status, seq: self.ops.next_seq(id).unwrap_or(0) }
    }

    /// Stores an event of op `id` and wakes its followers.
    pub fn emit(&self, id: &str, data: Value) -> Result<()> {
        let seq = self.ops.append(id, &data)?;
        if let Some(l) = self.live.lock().unwrap().get(id) {
            l.notify.send_replace(seq + 1);
        }
        Ok(())
    }

    fn emitter(self: &Arc<Self>, id: &str) -> impl Fn(Value) + Send + Sync + 'static {
        let (d, id) = (self.clone(), id.to_string());
        move |data| {
            if let Err(e) = d.emit(&id, data) {
                eprintln!("worker daemon: op {id}: event lost: {e:#}");
            }
        }
    }

    fn box_sink(self: &Arc<Self>, id: &str) -> crate::stack::Sink {
        let emit = self.emitter(id);
        Arc::new(move |kind: &str, data: Value| emit(json!({"box": kind, "data": data})))
    }

    /// The laptop names worktrees by path; only this worker's own may be touched.
    fn own_worktree(&self, wt: &Path) -> Result<()> {
        let plain = wt.components().all(|c| matches!(c, Component::RootDir | Component::Normal(_)));
        ensure!(plain && wt.starts_with(self.root.join("data/worktrees")), "{} is not a worktree of this worker", wt.display());
        Ok(())
    }

    fn owners_dir(&self) -> PathBuf {
        self.root.join("data/worker/owners")
    }

    /// Box key → the client that started it.
    fn owners(&self) -> Vec<(String, String)> {
        std::fs::read_dir(self.owners_dir()).into_iter().flatten().flatten()
            .filter_map(|e| Some((e.file_name().to_str()?.to_string(), std::fs::read_to_string(e.path()).ok()?)))
            .collect()
    }

    async fn run_op(self: Arc<Self>, id: String, op: String, a: Value, owner: Session) -> Result<Value> {
        let exec = self.exec.clone();
        Ok(match op.as_str() {
            "agent_job" => {
                let spec: JobSpec = args(&op, a)?;
                // Both name files on this host (data/jobs/<id>, the proxy allowlist) and a container.
                crate::stack::check_key(&spec.id)?;
                crate::stack::check_key(&spec.proxy_key)?;
                ensure!(spec.refs.is_empty(), "/refs mounts can't come from the laptop: its paths mean nothing here");
                if let Some(wt) = &spec.worktree {
                    self.own_worktree(wt)?;
                    crate::runner::check_workspace(&spec.agent, wt)?;
                }
                let emit = self.emitter(&id);
                let secret = spec.token.1.clone();
                let mut sink = |line: &str, _: &Signal| emit(json!({"line": crate::runner::redact(line, &secret)}));
                serde_json::to_value(exec.agent_job(spec, &id, &mut sink).await?)?
            }
            "gate" => {
                let g: GateArgs = args(&op, a)?;
                crate::stack::check_key(&g.spec.key)?;
                self.own_worktree(&g.spec.wt)?;
                ensure!(g.spec.repo.commands.setup_host.is_none(), "`setup_host` runs with the laptop's credentials; not on a worker");
                if let Some(base) = &g.spec.base_sha {
                    commit_id(base)?;
                }
                std::fs::create_dir_all(self.owners_dir())?;
                std::fs::write(self.owners_dir().join(&g.spec.key), &owner.client)?;
                serde_json::to_value(exec.gate(&g.spec, g.kind, self.box_sink(&id)).await?)?
            }
            "git" => {
                let g: GitArgs = args(&op, a)?;
                self.own_worktree(&g.wt)?;
                match &g.op {
                    GitOp::Diff { base, .. } | GitOp::ChangedFiles { base } | GitOp::Squash { base, .. } => commit_id(base)?,
                    GitOp::ResetTo { sha } => commit_id(sha)?,
                    GitOp::Head | GitOp::CommitAll { .. } => {}
                }
                serde_json::to_value(exec.git(&g.wt, g.op).await?)?
            }
            "prepare_worktree" => {
                let mut spec: WorktreeSpec = args(&op, a)?;
                crate::stack::check_key(&spec.key)?;
                crate::git::check_branch(&spec.branch)?;
                commit_id(&spec.start)?;
                spec.source = None; // a worker only has the bare repo the tunnel filled
                serde_json::to_value(exec.prepare_worktree(&spec).await?)?
            }
            "restart" => {
                let r: RestartArgs = args(&op, a)?;
                self.own_worktree(&r.wt)?;
                crate::git::check_branch(&r.branch)?;
                commit_id(&r.base)?;
                exec.restart(&r.wt, &r.branch, &r.base).await?;
                Value::Null
            }
            "forget" | "sweep" | "teardown" => {
                let k: KeyArgs = args(&op, a)?;
                crate::stack::check_key(&k.key)?;
                match op.as_str() {
                    "forget" => exec.forget(&k.key).await?,
                    "sweep" => exec.sweep(&k.key, self.box_sink(&id)).await?,
                    _ => exec.teardown(&k.key).await?,
                }
                if op != "sweep" {
                    let _ = std::fs::remove_file(self.owners_dir().join(&k.key));
                }
                Value::Null
            }
            "reap" => {
                let r: ReapArgs = args(&op, a)?;
                // Only this laptop's boxes go: every box another client started stays.
                let mut keep = r.keep;
                keep.extend(self.owners().into_iter().filter(|(_, c)| c != &owner.client).map(|(k, _)| k));
                keep.sort();
                keep.dedup();
                let reaped = exec.reap(keep).await?;
                for k in &reaped.removed {
                    if crate::stack::valid_key(k) && std::fs::read_to_string(self.owners_dir().join(k)).is_ok_and(|c| c == owner.client) {
                        let _ = std::fs::remove_file(self.owners_dir().join(k));
                    }
                }
                serde_json::to_value(reaped)?
            }
            other => bail!("unknown op {other}"),
        })
    }

    /// Stored events from `from`, then live ones, then the result.
    async fn follow(self: Arc<Self>, id: String, from: u64, out: mpsc::Sender<Msg>) {
        if let Err(e) = self.follow_inner(&id, from, &out).await {
            let _ = out.send(Msg::Result { id, ok: None, err: Some(format!("{e:#}")) }).await;
        }
    }

    async fn follow_inner(&self, id: &str, from: u64, out: &mpsc::Sender<Msg>) -> Result<()> {
        let mut rx = self.live.lock().unwrap().get(id).map(|l| l.notify.subscribe());
        ensure!(self.ops.status(id)?.is_some(), "unknown op {id}");
        let _ = self.ops.touch(id, crate::db::now());
        let mut reader = self.ops.reader(id)?;
        loop {
            // Status first: once it is terminal, every event is already on disk.
            let status = self.ops.status(id)?;
            for (seq, data) in reader.read_new()? {
                if seq >= from && out.send(Msg::Event { id: id.into(), seq, data }).await.is_err() {
                    return Ok(());
                }
            }
            if let Some(s) = status.filter(|s| s.terminal()) {
                let (ok, err) = match self.ops.result(id)? {
                    Some(Ok(v)) => (Some(v), None),
                    Some(Err(e)) => (None, Some(e)),
                    None => (None, Some(format!("op {id} ended ({}) without a result", s.as_str()))),
                };
                let _ = self.ops.touch(id, crate::db::now());
                let _ = out.send(Msg::Result { id: id.into(), ok, err }).await;
                return Ok(());
            }
            let woke = match rx.as_mut() {
                Some(rx) => tokio::select! {
                    r = rx.changed() => r.is_ok(),
                    _ = out.closed() => return Ok(()),
                },
                None => tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(500)) => true,
                    _ = out.closed() => return Ok(()),
                },
            };
            if !woke {
                rx = None; // the op task is gone; its status settles the loop
            }
        }
    }

    fn cancel(&self, id: &str) -> Result<()> {
        self.stop(id, Status::Cancelled, "cancelled")
    }

    /// Hourly cleanup: a running op no client followed for 24 h (spec §4.3).
    pub fn abandon(&self, id: &str) -> Result<()> {
        self.stop(id, Status::Abandoned, "abandoned: no client followed it for 24 h")
    }

    /// `finish` keeps the first verdict under its lock, so this can't mix with the op's own.
    fn stop(&self, id: &str, status: Status, why: &str) -> Result<()> {
        let live = self.live.lock().unwrap().remove(id);
        if let Some(l) = &live {
            l.task.abort(); // drops the executor's future: containers and processes go with it
        }
        self.ops.finish(id, &Err(why.into()), status)?;
        if let Some(l) = live {
            l.notify.send_replace(u64::MAX);
        }
        Ok(())
    }
}
```

- [ ] **Step 5: Run the tests to verify they pass**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat worker::daemon`
Expected: `test result: ok. 8 passed`.

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat`
Expected: `test result: ok.` with `0 failed`.

- [ ] **Step 6: Commit**

```bash
git add crates/dat/src/worker
git commit -m "feat(worker): daemon with durable ops and a checked trust boundary

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 6: `RemoteExecutor`: transport, resume, reconnect

**Files:**
- Create: `crates/dat/src/worker/remote.rs`
- Modify: `crates/dat/src/worker/mod.rs` (`pub mod remote;`, `settled`)
- Test: `crates/dat/src/worker/remote.rs` (`mod tests`)

**Interfaces:**
- Consumes: `proto::*`, `daemon::{spawn, socket_path, OUT_CAP}`, `testing::{fake_job, FakeExecutor}` (tests), `executor::*`.
- Produces:
  - `enum Transport { Command(Vec<String>), Unix(PathBuf) }`
  - `struct Timing { base, max, give_up: Duration }` (`Default`: 1 s, 30 s, 15 min)
  - `RemoteExecutor::new(name: &str, root: &Path, transport: Transport, jobs: usize) -> Result<Self>`, `.with_timing(Timing) -> Self`, `.with_relay_exe(PathBuf) -> Self`, `.drop_connection(&self)`, `.client_id(&self) -> String` (`<hostname>:<laptop root>`, sent in `hello`)
  - `RemoteExecutor::call(&self, id, op, args: &Value, on_event: impl FnMut(&Arc<Conn>, &Value) -> Result<()> + Send) -> Result<Value>`: resumes across reconnects
  - `RemoteExecutor::call_once(…same…) -> Result<Value>`: one connection, never resumed (tunnel ops: a tunnel dies with its connection)
  - `pub(crate) async fn conn(&self) -> Result<Arc<Conn>>`
  - `pub struct Conn` with separate reader and writer tasks; `pub(crate) tunnels: Mutex<HashMap<String, mpsc::Sender<Option<Vec<u8>>>>>` (bounded, `TUNNEL_CAP = 64` chunks), `async send(&self, Msg) -> bool`, `sender(&self) -> mpsc::Sender<Msg>`, `subscribe`, `unsubscribe`, `start_op(&self, id, op, &Value) -> Option<Msg>`, `kill(&self)`
  - `fn remote_error(worker: &str, err: &str) -> anyhow::Error` (`WorkerRestarted` for daemon-restart results)
  - `worker::settled_err(e: &anyhow::Error) -> bool`: false for `WorkerLost`/`VersionMismatch` (the op may still run), true otherwise
  - `impl Executor for RemoteExecutor`; `resume_job` follows an op after a laptop restart (start with null args is a no-op for a known id). Code sync and fetch-back are wired in Task 8.
  - Laptop files: `data/jobs/<job>/stream.jsonl` (lines applied once), `data/workers/ops/<op>.seq` (last applied seq while an op runs), `data/workers/<name>/rpc.pid` (the transport process)

- [ ] **Step 1: Write the failing tests**

Add `pub mod remote;` to `crates/dat/src/worker/mod.rs` after `pub mod proto;`, and append to that file:

```rust
/// A remote call ended with a verdict about its op (a result, a failure, a daemon restart),
/// not with a lost connection: only then may the laptop forget the op.
pub fn settled_err(e: &anyhow::Error) -> bool {
    e.downcast_ref::<WorkerLost>().is_none() && e.downcast_ref::<VersionMismatch>().is_none()
}
```

Create `crates/dat/src/worker/remote.rs` with only:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::daemon::{self, socket_path};
    use crate::worker::testing::{fake_job, FakeExecutor};
    use dat_core::stream::Signal;

    fn fast() -> Timing {
        Timing { base: Duration::from_millis(50), max: Duration::from_millis(200), give_up: Duration::from_secs(10) }
    }

    async fn pair() -> (tempfile::TempDir, tempfile::TempDir, daemon::Handle, RemoteExecutor) {
        let (laptop, worker) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let d = daemon::spawn(worker.path(), "w", Arc::new(FakeExecutor), "/nonexistent/dat".into()).await.unwrap();
        let r = RemoteExecutor::new("w", laptop.path(), Transport::Unix(socket_path(worker.path())), 2).unwrap().with_timing(fast());
        (laptop, worker, d, r)
    }

    #[tokio::test]
    async fn stream_lines_arrive_once_across_a_dropped_connection() {
        let (laptop, _worker, _d, r) = pair().await;
        let lines: Vec<String> = (0..10).map(|i| format!("l{i}")).collect();
        let spec = fake_job(&lines.iter().map(String::as_str).collect::<Vec<_>>(), 100);
        let mut seen = vec![];
        let exec: &dyn Executor = &r;
        let mut on_line = |line: &str, _: &Signal| {
            seen.push(line.to_string());
            if seen.len() == 3 {
                r.drop_connection(); // the pipe dies mid-job
            }
        };
        let out = exec.agent_job(spec, "op-drop", &mut on_line).await.unwrap();
        assert_eq!(seen, lines, "every line once, in order");
        let transcript = std::fs::read_to_string(laptop.path().join("data/jobs/job-1/stream.jsonl")).unwrap();
        assert_eq!(transcript, lines.iter().map(|l| format!("{l}\n")).collect::<String>());
        assert_eq!(out.output, Some(json!({"status": "done"})));
        assert!(!laptop.path().join("data/workers/ops/op-drop.seq").exists());
    }

    #[tokio::test]
    async fn a_restarted_daemon_is_a_typed_error() {
        let (_laptop, worker, d, r) = pair().await;
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let mut tx = Some(tx);
        let exec: &dyn Executor = &r;
        let mut on_line = |_: &str, _: &Signal| {
            if let Some(tx) = tx.take() {
                let _ = tx.send(());
            }
        };
        let job = exec.agent_job(fake_job(&["a"; 30], 200), "op-restart", &mut on_line);
        let root = worker.path().to_path_buf();
        let restart = async move {
            rx.await.unwrap();
            d.kill();
            daemon::spawn(&root, "w", Arc::new(FakeExecutor), "/nonexistent/dat".into()).await.unwrap()
        };
        let (out, _d2) = tokio::join!(job, restart);
        let e = out.unwrap_err();
        assert!(e.downcast_ref::<WorkerRestarted>().is_some(), "{e:#}");
        assert!(crate::worker::settled_err(&e), "a restart is a verdict: the op is gone");
    }

    #[tokio::test]
    async fn a_version_mismatch_is_not_retried() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("old.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        tokio::spawn(async move {
            loop {
                let (s, _) = listener.accept().await.unwrap();
                let (r, mut w) = s.into_split();
                let _ = BufReader::new(r).lines().next_line().await;
                proto::write_msg(&mut w, &Msg::Ok(json!({"version": 99, "worker": "old"}))).await.unwrap();
            }
        });
        let r = RemoteExecutor::new("old", tmp.path(), Transport::Unix(sock), 1).unwrap().with_timing(fast());
        let exec: &dyn Executor = &r;
        let started = Instant::now();
        let e = exec.head(Path::new("/w")).await.unwrap_err();
        assert!(e.downcast_ref::<VersionMismatch>().is_some(), "{e:#}");
        assert!(e.to_string().starts_with("update dat on old"), "{e}");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!crate::worker::settled_err(&e));
    }

    #[tokio::test]
    async fn an_unreachable_worker_is_lost_after_the_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let r = RemoteExecutor::new("gone", tmp.path(), Transport::Unix(tmp.path().join("none.sock")), 1).unwrap()
            .with_timing(Timing { base: Duration::from_millis(20), max: Duration::from_millis(50), give_up: Duration::from_millis(300) });
        let exec: &dyn Executor = &r;
        let e = exec.head(Path::new("/w")).await.unwrap_err();
        assert!(e.downcast_ref::<WorkerLost>().is_some(), "{e:#}");
        assert!(!crate::worker::settled_err(&e), "the op may still run: keep it");
    }

    #[tokio::test]
    async fn gates_git_and_reap_go_through_the_worker() {
        let (_laptop, worker, _d, r) = pair().await;
        let events = Arc::new(Mutex::new(vec![]));
        let ev = events.clone();
        let sink: crate::stack::Sink = Arc::new(move |kind: &str, data: Value| ev.lock().unwrap().push((kind.to_string(), data)));
        let wt = worker.path().join("data/worktrees/K-1");
        let spec = GateSpec { key: "K-1".into(), repo_name: "calc".into(), repo: serde_yaml::from_str("vcs: local").unwrap(),
            wt: wt.clone(), base_sha: None, managed: true };
        let exec: &dyn Executor = &r;
        let results = exec.gate(&spec, GateKind::Tests, sink).await.unwrap();
        assert_eq!(results, vec![GateResult { name: "tests".into(), ok: true, output: String::new() }]);
        assert_eq!(*events.lock().unwrap(), vec![("box_up".to_string(), json!({"waited_secs": 0}))]);
        assert_eq!(exec.head(&wt).await.unwrap(), "f00d");
        assert_eq!(exec.commit_all(&wt, "m").await.unwrap().as_deref(), Some("c0ffee"));
        assert_eq!(exec.reap(vec!["K-1".into()]).await.unwrap().removed, ["K-1"]);
        assert_eq!(exec.worker(), Some("w"));
    }
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat worker::remote`
Expected: compile errors: `cannot find type `RemoteExecutor``.

- [ ] **Step 3: Write `RemoteExecutor`**

Put this above the tests:

```rust
//! The laptop's end of a worker (spec §4): `RemoteExecutor` sends each `Executor` call as an
//! op over one connection per worker, resumes ops across reconnects from the last applied seq,
//! and writes agent stream lines into this machine's `data/jobs/<id>/stream.jsonl`, so the
//! app's live transcript and quota tracking work unchanged. Each connection has a reader task
//! and a writer task; queues are bounded, so a stuck peer slows its senders instead of growing.

use super::proto::{self, Msg, SeqGate};
use super::{VersionMismatch, WorkerLost, WorkerRestarted};
use crate::executor::{BoxFut, Executor, FetchSpec, GateKind, GateSpec, GitOp, GitOut, JobSpec, LineSink, Reaped, SyncSpec, WorktreeSpec};
use crate::gates::GateResult;
use crate::runner::{self, Outcome};
use anyhow::{bail, Context, Result};
use dat_core::stream::parse_line;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, BufReader, Lines};
use tokio::sync::{mpsc, oneshot};

const PING_EVERY: Duration = Duration::from_secs(10);
/// No line from the worker for this long (two missed pongs): the connection is dead.
const SILENCE_LIMIT: Duration = Duration::from_secs(25);
const HELLO_TIMEOUT: Duration = Duration::from_secs(30);
/// Chunks queued for one tunnel's local end.
pub const TUNNEL_CAP: usize = 64;

type BoxRead = Box<dyn AsyncRead + Send + Unpin>;
type BoxWrite = Box<dyn AsyncWrite + Send + Unpin>;

#[derive(Debug, Clone)]
pub enum Transport {
    /// A process speaking the RPC on its stdio: `ssh … dat worker rpc --root …`, or
    /// `dat worker rpc --root <dir>` itself for loopback.
    Command(Vec<String>),
    /// The daemon socket directly (in-process tests).
    Unix(PathBuf),
}

/// Reconnect backoff (`base`, doubling up to `max`) and how long a worker may stay unreachable.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub base: Duration,
    pub max: Duration,
    pub give_up: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self { base: Duration::from_secs(1), max: Duration::from_secs(30), give_up: Duration::from_secs(15 * 60) }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// One connection to a worker daemon; dead for good once either of its tasks ends.
pub struct Conn {
    tx: mpsc::Sender<Msg>,
    subs: Mutex<HashMap<String, mpsc::UnboundedSender<Msg>>>,
    starts: Mutex<HashMap<String, oneshot::Sender<Msg>>>,
    /// Tunnel id → the local end's input (`None` closes it).
    pub(crate) tunnels: Mutex<HashMap<String, mpsc::Sender<Option<Vec<u8>>>>>,
    dead: AtomicBool,
    heard_ms: AtomicU64,
    tasks: Mutex<Vec<tokio::task::AbortHandle>>,
    child: Mutex<Option<tokio::process::Child>>,
}

impl Conn {
    fn spawn(lines: Lines<BufReader<BoxRead>>, w: BoxWrite, child: Option<tokio::process::Child>) -> Arc<Conn> {
        let (tx, rx) = mpsc::channel(super::daemon::OUT_CAP);
        let conn = Arc::new(Conn {
            tx, subs: Mutex::new(HashMap::new()), starts: Mutex::new(HashMap::new()), tunnels: Mutex::new(HashMap::new()),
            dead: AtomicBool::new(false), heard_ms: AtomicU64::new(now_ms()), tasks: Mutex::new(vec![]), child: Mutex::new(child),
        });
        let (c1, c2) = (conn.clone(), conn.clone());
        let reader = tokio::spawn(async move {
            c1.read(lines).await;
            c1.kill();
        });
        let writer = tokio::spawn(async move {
            c2.write(w, rx).await;
            c2.kill();
        });
        conn.tasks.lock().unwrap().extend([reader.abort_handle(), writer.abort_handle()]);
        conn
    }

    async fn read(&self, mut lines: Lines<BufReader<BoxRead>>) {
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    self.heard_ms.store(now_ms(), Ordering::SeqCst);
                    match proto::decode(&line) {
                        Ok(m) => self.route(m).await,
                        Err(e) => eprintln!("worker connection: {e:#}"),
                    }
                }
                Ok(None) | Err(_) => return,
            }
        }
    }

    async fn write(&self, mut w: BoxWrite, mut rx: mpsc::Receiver<Msg>) {
        let mut ping = tokio::time::interval(PING_EVERY);
        ping.tick().await; // the first tick fires at once
        let mut n = 0u64;
        loop {
            tokio::select! {
                m = rx.recv() => match m {
                    Some(m) => if proto::write_msg(&mut w, &m).await.is_err() { return },
                    None => return,
                },
                _ = ping.tick() => {
                    let silent = now_ms().saturating_sub(self.heard_ms.load(Ordering::SeqCst));
                    if silent > SILENCE_LIMIT.as_millis() as u64 {
                        eprintln!("worker connection: silent for {} s, reconnecting", silent / 1000);
                        return;
                    }
                    n += 1;
                    if proto::write_msg(&mut w, &Msg::Ping(n)).await.is_err() { return }
                }
            }
        }
    }

    async fn route(&self, m: Msg) {
        match m {
            Msg::Started { ref id, .. } => {
                let waiting = self.starts.lock().unwrap().remove(id);
                if let Some(tx) = waiting {
                    let _ = tx.send(m);
                }
            }
            Msg::Event { ref id, .. } | Msg::Result { ref id, .. } => {
                let sub = self.subs.lock().unwrap().get(id).cloned();
                if let Some(tx) = sub {
                    let _ = tx.send(m);
                }
            }
            Msg::Chunk { id, b64, eof, .. } => {
                let local = if eof { self.tunnels.lock().unwrap().remove(&id) } else { self.tunnels.lock().unwrap().get(&id).cloned() };
                let Some(tx) = local else { return };
                if eof {
                    let _ = tx.send(None).await;
                    return;
                }
                match proto::unb64(&b64) {
                    // Waits while the local end is behind: backpressure, through the socket, to the worker.
                    Ok(bytes) => {
                        let _ = tx.send(Some(bytes)).await;
                    }
                    Err(e) => {
                        eprintln!("worker tunnel {id}: {e:#}");
                        self.tunnels.lock().unwrap().remove(&id); // only this tunnel fails
                    }
                }
            }
            Msg::Error(e) => eprintln!("worker: {e}"),
            _ => {}
        }
    }

    fn is_dead(&self) -> bool {
        self.dead.load(Ordering::SeqCst)
    }

    pub(crate) async fn send(&self, m: Msg) -> bool {
        !self.is_dead() && self.tx.send(m).await.is_ok()
    }

    pub(crate) fn sender(&self) -> mpsc::Sender<Msg> {
        self.tx.clone()
    }

    pub(crate) fn kill(&self) {
        self.dead.store(true, Ordering::SeqCst);
        for t in self.tasks.lock().unwrap().drain(..) {
            t.abort();
        }
        if let Some(c) = self.child.lock().unwrap().as_mut() {
            let _ = c.start_kill();
        }
        self.subs.lock().unwrap().clear();
        self.starts.lock().unwrap().clear();
        self.tunnels.lock().unwrap().clear();
    }

    pub(crate) fn subscribe(&self, id: &str) -> mpsc::UnboundedReceiver<Msg> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.subs.lock().unwrap().insert(id.into(), tx);
        rx
    }

    pub(crate) fn unsubscribe(&self, id: &str) {
        self.subs.lock().unwrap().remove(id);
    }

    /// Sends `start` and waits for its `started`; `None` once the connection is gone.
    pub(crate) async fn start_op(&self, id: &str, op: &str, args: &Value) -> Option<Msg> {
        let (tx, rx) = oneshot::channel();
        self.starts.lock().unwrap().insert(id.into(), tx);
        if !self.send(Msg::Start { id: id.into(), op: op.into(), args: args.clone() }).await {
            return None;
        }
        rx.await.ok()
    }
}

/// A worker's failure text as an error; a daemon restart becomes `WorkerRestarted`.
pub fn remote_error(worker: &str, err: &str) -> anyhow::Error {
    if err.starts_with("WorkerRestarted") {
        anyhow::Error::new(WorkerRestarted)
    } else {
        anyhow::anyhow!("worker {worker}: {err}")
    }
}

/// Cancels the op when its caller goes away mid-call (a stopped run), not when the process dies:
/// then the op keeps running and a restarted `dat serve` follows it again.
struct CancelGuard<'a> {
    exec: &'a RemoteExecutor,
    id: &'a str,
    armed: bool,
}

impl Drop for CancelGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            if let Some(c) = self.exec.live_conn() {
                let _ = c.tx.try_send(Msg::Cancel { id: self.id.into() });
            }
            self.exec.clear_seq(self.id);
        }
    }
}

pub struct RemoteExecutor {
    name: String,
    /// The laptop's root: transcripts, op seq files, the transport's pid file.
    root: PathBuf,
    transport: Transport,
    timing: Timing,
    pub(crate) relay_exe: PathBuf,
    /// Agent jobs at once on this worker (its `jobs:`); `--max-jobs` doesn't count them.
    jobs: tokio::sync::Semaphore,
    current: Mutex<Option<Arc<Conn>>>,
    connecting: tokio::sync::Mutex<()>,
}

impl Drop for RemoteExecutor {
    fn drop(&mut self) {
        self.drop_connection();
    }
}

impl RemoteExecutor {
    pub fn new(name: &str, root: &Path, transport: Transport, jobs: usize) -> Result<Self> {
        Ok(Self {
            name: name.into(), root: root.to_path_buf(), transport, timing: Timing::default(),
            relay_exe: std::env::current_exe()?, jobs: tokio::sync::Semaphore::new(jobs.max(1)),
            current: Mutex::new(None), connecting: tokio::sync::Mutex::new(()),
        })
    }

    pub fn with_timing(mut self, timing: Timing) -> Self {
        self.timing = timing;
        self
    }

    pub fn with_relay_exe(mut self, exe: PathBuf) -> Self {
        self.relay_exe = exe;
        self
    }

    /// Who this laptop is to the worker: boxes it starts there are reaped only by it.
    pub fn client_id(&self) -> String {
        format!("{}:{}", super::hostname(), self.root.display())
    }

    fn live_conn(&self) -> Option<Arc<Conn>> {
        self.current.lock().unwrap().clone().filter(|c| !c.is_dead())
    }

    /// Drops the connection the way a network failure would.
    pub fn drop_connection(&self) {
        if let Some(c) = self.current.lock().unwrap().take() {
            c.kill();
        }
    }

    async fn open(&self) -> Result<Arc<Conn>> {
        let (r, mut w, child): (BoxRead, BoxWrite, Option<tokio::process::Child>) = match &self.transport {
            Transport::Command(argv) => {
                let (prog, rest) = argv.split_first().context("empty worker command")?;
                let mut child = tokio::process::Command::new(prog).args(rest)
                    .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::inherit())
                    .kill_on_drop(true).spawn().with_context(|| format!("start {prog}"))?;
                let dir = self.root.join("data/workers").join(&self.name);
                std::fs::create_dir_all(&dir)?;
                std::fs::write(dir.join("rpc.pid"), child.id().unwrap_or(0).to_string())?;
                let r = child.stdout.take().context("transport stdout")?;
                let w = child.stdin.take().context("transport stdin")?;
                (Box::new(r), Box::new(w), Some(child))
            }
            Transport::Unix(p) => {
                let (r, w) = tokio::net::UnixStream::connect(p).await.with_context(|| p.display().to_string())?.into_split();
                (Box::new(r), Box::new(w), None)
            }
        };
        let mut lines = BufReader::new(r).lines();
        proto::write_msg(&mut w, &Msg::Hello { version: proto::VERSION, client: self.client_id() }).await?;
        let reply = tokio::time::timeout(HELLO_TIMEOUT, lines.next_line()).await.context("no handshake reply")??
            .context("the worker closed the connection during the handshake")?;
        proto::check_hello_reply(&self.name, &proto::decode(&reply)?)?;
        Ok(Conn::spawn(lines, w, child))
    }

    /// The live connection, or a new one, retried with backoff for `timing.give_up`.
    pub(crate) async fn conn(&self) -> Result<Arc<Conn>> {
        if let Some(c) = self.live_conn() {
            return Ok(c);
        }
        let _one = self.connecting.lock().await;
        if let Some(c) = self.live_conn() {
            return Ok(c);
        }
        let since = Instant::now();
        let mut delay = self.timing.base;
        loop {
            match self.open().await {
                Ok(c) => {
                    *self.current.lock().unwrap() = Some(c.clone());
                    return Ok(c);
                }
                Err(e) if e.downcast_ref::<VersionMismatch>().is_some() => return Err(e),
                Err(e) => {
                    if since.elapsed() >= self.timing.give_up {
                        return Err(WorkerLost { worker: self.name.clone(), secs: since.elapsed().as_secs(), last: format!("{e:#}") }.into());
                    }
                    eprintln!("worker {}: {e:#}; retrying in {:.1} s", self.name, delay.as_secs_f32());
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(self.timing.max);
                }
            }
        }
    }

    fn seq_file(&self, id: &str) -> PathBuf {
        self.root.join("data/workers/ops").join(format!("{id}.seq"))
    }

    fn load_seq(&self, id: &str) -> u64 {
        std::fs::read_to_string(self.seq_file(id)).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0)
    }

    fn save_seq(&self, id: &str, next: u64) {
        let p = self.seq_file(id);
        let _ = std::fs::create_dir_all(p.parent().unwrap_or(&self.root));
        let _ = std::fs::write(p, next.to_string());
    }

    fn clear_seq(&self, id: &str) {
        let _ = std::fs::remove_file(self.seq_file(id));
    }

    /// One attempt on `conn`; `Ok(None)` when the connection died before the result.
    async fn call_on(&self, conn: &Arc<Conn>, id: &str, op: &str, args: &Value, gate: &mut SeqGate,
        on_event: &mut (dyn FnMut(&Arc<Conn>, &Value) -> Result<()> + Send)) -> Result<Option<Value>> {
        let mut rx = conn.subscribe(id);
        let result = async {
            let Some(started) = conn.start_op(id, op, args).await else { return Ok(None) };
            if let Msg::Started { status, .. } = &started {
                if let Some(e) = status.strip_prefix("error: ") {
                    bail!("worker {}: {op}: {e}", self.name);
                }
            }
            if !conn.send(Msg::Follow { id: id.into(), from_seq: gate.next }).await {
                return Ok(None);
            }
            while let Some(m) = rx.recv().await {
                match m {
                    Msg::Event { seq, data, .. } => {
                        if gate.accept(seq)? {
                            on_event(conn, &data)?;
                            self.save_seq(id, gate.next);
                        }
                    }
                    Msg::Result { ok, err, .. } => {
                        return match err {
                            Some(e) => Err(remote_error(&self.name, &e)),
                            None => Ok(Some(ok.unwrap_or(Value::Null))),
                        };
                    }
                    _ => {}
                }
            }
            Ok(None)
        }.await;
        conn.unsubscribe(id);
        result
    }

    /// Starts op `op` as `id` (a no-op if the worker knows it) and follows it to its result,
    /// across reconnects. `on_event` sees each event once, in seq order (spec §4.3).
    pub async fn call(&self, id: &str, op: &str, args: &Value,
        mut on_event: impl FnMut(&Arc<Conn>, &Value) -> Result<()> + Send) -> Result<Value> {
        let mut gate = SeqGate::new(self.load_seq(id));
        let mut guard = CancelGuard { exec: self, id, armed: true };
        loop {
            let conn = self.conn().await?;
            match self.call_on(&conn, id, op, args, &mut gate, &mut on_event).await {
                Ok(Some(v)) => {
                    guard.armed = false;
                    self.clear_seq(id);
                    return Ok(v);
                }
                Ok(None) => {
                    conn.kill();
                    tokio::time::sleep(self.timing.base).await; // then resume on a new connection
                }
                Err(e) => {
                    guard.armed = false;
                    self.clear_seq(id);
                    return Err(e);
                }
            }
        }
    }

    /// Like `call`, on one connection only: ops whose tunnels die with their connection are
    /// never resumed; the caller cancels and starts a new one.
    pub async fn call_once(&self, id: &str, op: &str, args: &Value,
        mut on_event: impl FnMut(&Arc<Conn>, &Value) -> Result<()> + Send) -> Result<Value> {
        let conn = self.conn().await?;
        let mut gate = SeqGate::new(0);
        match self.call_on(&conn, id, op, args, &mut gate, &mut on_event).await? {
            Some(v) => Ok(v),
            None => {
                conn.kill();
                bail!("worker {}: the connection dropped during {op}", self.name)
            }
        }
    }

    async fn simple<T: DeserializeOwned>(&self, op: &str, args: Value) -> Result<T> {
        let id = runner::random_key()?;
        let v = self.call(&id, op, &args, |_, _| Ok(())).await?;
        serde_json::from_value(v).with_context(|| format!("worker {}: {op} reply", self.name))
    }

    /// Follows agent op `op` (new or known) into job `job`'s transcript on this machine.
    async fn follow_job(&self, op: &str, job: &str, args: &Value, on_line: LineSink<'_>) -> Result<Outcome> {
        let _slot = self.jobs.acquire().await?;
        let dir = self.root.join("data/jobs").join(job);
        std::fs::create_dir_all(&dir)?;
        let mut transcript = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("stream.jsonl"))?;
        let out = self.call(op, "agent_job", args, |_, data| {
            use std::io::Write;
            let line = data["line"].as_str().unwrap_or_default();
            writeln!(transcript, "{line}")?;
            on_line(line, &parse_line(line));
            Ok(())
        }).await?;
        Ok(serde_json::from_value(out)?)
    }
}

fn forward_box(sink: &crate::stack::Sink, data: &Value) {
    if let Some(kind) = data["box"].as_str() {
        sink(kind, data["data"].clone());
    }
}

impl Executor for RemoteExecutor {
    fn worker(&self) -> Option<&str> {
        Some(&self.name)
    }

    fn sync_code<'a>(&'a self, _spec: &'a SyncSpec) -> BoxFut<'a, ()> {
        Box::pin(async move { bail!("worker {}: code sync is not available yet", self.name) })
    }

    fn fetch_commits<'a>(&'a self, _spec: &'a FetchSpec) -> BoxFut<'a, Option<String>> {
        Box::pin(async move { bail!("worker {}: fetch-back is not available yet", self.name) })
    }

    fn prepare_worktree<'a>(&'a self, spec: &'a WorktreeSpec) -> BoxFut<'a, PathBuf> {
        Box::pin(async move { self.simple("prepare_worktree", serde_json::to_value(spec)?).await })
    }

    fn restart<'a>(&'a self, wt: &'a Path, branch: &'a str, base: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move { self.simple::<Value>("restart", json!({"wt": wt, "branch": branch, "base": base})).await.map(drop) })
    }

    fn forget<'a>(&'a self, key: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move { self.simple::<Value>("forget", json!({"key": key})).await.map(drop) })
    }

    fn agent_job<'a>(&'a self, spec: JobSpec, op: &'a str, on_line: LineSink<'a>) -> BoxFut<'a, Outcome> {
        Box::pin(async move {
            runner::job_dir(&self.root, &spec.id, &spec.input)?;
            let args = serde_json::to_value(&spec)?;
            self.follow_job(op, &spec.id, &args, on_line).await
        })
    }

    fn resume_job<'a>(&'a self, op: &'a str, job: &'a str, on_line: LineSink<'a>) -> BoxFut<'a, Outcome> {
        // A known id is never started twice, so no arguments (and no token) are needed.
        Box::pin(async move { self.follow_job(op, job, &Value::Null, on_line).await })
    }

    fn cancel<'a>(&'a self, op: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move {
            self.conn().await?.send(Msg::Cancel { id: op.into() }).await;
            self.clear_seq(op);
            Ok(())
        })
    }

    fn gate<'a>(&'a self, spec: &'a GateSpec, kind: GateKind, sink: crate::stack::Sink) -> BoxFut<'a, Vec<GateResult>> {
        Box::pin(async move {
            let id = runner::random_key()?;
            let v = self.call(&id, "gate", &json!({"spec": spec, "kind": kind}), |_, data| {
                forward_box(&sink, data);
                Ok(())
            }).await?;
            Ok(serde_json::from_value(v)?)
        })
    }

    fn git<'a>(&'a self, wt: &'a Path, op: GitOp) -> BoxFut<'a, GitOut> {
        Box::pin(async move { self.simple("git", json!({"wt": wt, "op": op})).await })
    }

    fn sweep<'a>(&'a self, key: &'a str, sink: crate::stack::Sink) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let id = runner::random_key()?;
            self.call(&id, "sweep", &json!({"key": key}), |_, data| {
                forward_box(&sink, data);
                Ok(())
            }).await.map(drop)
        })
    }

    fn teardown<'a>(&'a self, key: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move { self.simple::<Value>("teardown", json!({"key": key})).await.map(drop) })
    }

    fn reap<'a>(&'a self, keep: Vec<String>) -> BoxFut<'a, Reaped> {
        Box::pin(async move { self.simple("reap", json!({"keep": keep})).await })
    }
}
```

- [ ] **Step 4: Run the tests to verify they pass**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat worker::remote`
Expected: `test result: ok. 5 passed` (the restart test takes about a second).

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat`
Expected: `test result: ok.` with `0 failed`.

- [ ] **Step 5: Commit**

```bash
git add crates/dat/src/worker
git commit -m "feat(worker): RemoteExecutor with resume and reconnect backoff

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 7: Worker processes: `dat worker daemon | rpc | relay`

**Files:**
- Create: `crates/dat/src/worker/pipe.rs`, `crates/dat/tests/worker_cli.rs`
- Modify: `crates/dat/src/worker/mod.rs` (`pub mod pipe;`), `crates/dat/src/worker/daemon.rs` (`run`, `worker_boxes`), `crates/dat/src/worker/testing.rs` (`test_dat_exe`, `StopDaemon`), `crates/dat/src/main.rs` (global `--root`, `Cmd::Worker`)
- Test: `crates/dat/tests/worker_cli.rs`, `crates/dat/src/worker/daemon.rs`, `crates/dat/src/worker/remote.rs`

**Interfaces:**
- Consumes: `daemon::spawn`, `Daemon::abandon`, `OpStore::cleanup`, `LocalExecutor`, `RemoteExecutor`, `Transport::Command`.
- Produces:
  - CLI: `dat [--root <dir>] worker daemon`, `dat --root <dir> worker rpc`, `dat worker relay --socket <path> --id <tunnel>` (hidden). `--root` is now a global flag, so `dat worker rpc --root <dir>` (spec §4.1) parses too.
  - `daemon::run(root: &Path) -> Result<()>`: single instance per root (`data/worker/daemon.lock`), writes `data/worker/daemon.pid`, then, before the socket binds, fails the old daemon's running ops and removes this root's `dat.job` containers (by `dat.root` label) and the lost jobs' allowlists (`remove_stale`); hourly cleanup.
  - `daemon::worker_boxes(root: &Path) -> Result<Boxes>` from `<root>/config/local/worker/profile.yaml` (`boxes:`), else defaults.
  - `pipe::rpc(root: &Path) -> Result<()>`, `pipe::relay(socket: &Path, id: &str) -> Result<()>`
  - test-only: `testing::test_dat_exe() -> PathBuf` (target/debug/dat, built by cargo because `crates/dat/tests/` exists), `testing::StopDaemon(PathBuf)` (kills the daemon of a root on drop)

- [ ] **Step 1: Write the failing integration test**

Create `crates/dat/tests/worker_cli.rs`:

```rust
//! `dat worker rpc` and `dat worker daemon` as processes (spec §4.1). Its presence also makes
//! cargo build target/debug/dat, which unit tests use as the git tunnel's relay.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

const DAT: &str = env!("CARGO_BIN_EXE_dat");
const HELLO: &str = r#"{"op":"hello","version":1,"client":"test"}"#;

struct Pipe {
    child: Child,
    stdin: ChildStdin,
    out: BufReader<ChildStdout>,
}

impl Pipe {
    fn open(root: &Path) -> Pipe {
        let mut child = Command::new(DAT).arg("--root").arg(root).args(["worker", "rpc"])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        Pipe { child, stdin, out }
    }

    fn ask(&mut self, line: &str) -> serde_json::Value {
        writeln!(self.stdin, "{line}").unwrap();
        self.stdin.flush().unwrap();
        let mut reply = String::new();
        self.out.read_line(&mut reply).unwrap();
        serde_json::from_str(&reply).unwrap_or_else(|e| panic!("{reply:?}: {e}"))
    }

    fn close(mut self) {
        drop(self.stdin);
        assert!(self.child.wait().unwrap().success());
    }
}

/// Stops the daemon a test started, also when the test fails.
struct StopDaemon<'a>(&'a Path);

impl Drop for StopDaemon<'_> {
    fn drop(&mut self) {
        if let Ok(pid) = std::fs::read_to_string(self.0.join("data/worker/daemon.pid")) {
            let _ = Command::new("kill").arg(pid.trim()).status();
        }
    }
}

#[test]
fn rpc_starts_the_daemon_on_demand_and_reuses_it() {
    let tmp = tempfile::tempdir().unwrap();
    // A space in the root: paths travel as argv, never through a shell.
    let root = tmp.path().join("worker root");
    let _stop = StopDaemon(&root);
    let mut p = Pipe::open(&root);
    let hello = p.ask(HELLO);
    assert_eq!(hello["ok"]["version"], 1, "{hello}");
    assert_eq!(p.ask(r#"{"ping":7}"#), serde_json::json!({"pong": 7}));
    p.close();
    let pid = std::fs::read_to_string(root.join("data/worker/daemon.pid")).unwrap();
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&root.join("data/worker/daemon.sock")), 0o600);
    assert_eq!(mode(&root.join("data/worker")), 0o700);
    // The daemon outlived the pipe (an SSH drop kills only the pipe); the next pipe reaches it.
    let mut p = Pipe::open(&root);
    assert_eq!(p.ask(HELLO)["ok"]["version"], 1);
    p.close();
    assert_eq!(std::fs::read_to_string(root.join("data/worker/daemon.pid")).unwrap(), pid);
}

#[test]
fn a_second_daemon_on_the_same_root_exits() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let _stop = StopDaemon(root);
    let mut p = Pipe::open(root);
    p.ask(HELLO);
    let out = Command::new(DAT).arg("--root").arg(root).args(["worker", "daemon"]).output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("already runs"), "{}", String::from_utf8_lossy(&out.stderr));
    p.close();
}
```

- [ ] **Step 2: Write the failing unit tests**

Append to `crates/dat/src/worker/testing.rs`:

```rust
/// target/debug/dat. Unit tests run from target/debug/deps/dat-<hash>; cargo builds the binary
/// beside it because the package has integration tests (crates/dat/tests/).
pub(crate) fn test_dat_exe() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dat = exe.parent().and_then(Path::parent).unwrap().join("dat");
    assert!(dat.is_file(), "{} is missing: run `cargo test -p dat`, which builds it for crates/dat/tests", dat.display());
    dat
}

/// Kills the `dat worker daemon` of a root when dropped.
pub(crate) struct StopDaemon(pub PathBuf);

impl Drop for StopDaemon {
    fn drop(&mut self) {
        if let Ok(pid) = std::fs::read_to_string(self.0.join("data/worker/daemon.pid")) {
            let _ = std::process::Command::new("kill").arg(pid.trim()).status();
        }
    }
}
```

Append inside `mod tests` of `crates/dat/src/worker/daemon.rs`:

```rust
    #[test]
    fn the_worker_owner_sets_its_box_limits() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(worker_boxes(tmp.path()).unwrap().max, crate::profile::Boxes::default().max);
        std::fs::create_dir_all(tmp.path().join("config/local/worker")).unwrap();
        std::fs::write(tmp.path().join("config/local/worker/profile.yaml"), "boxes: {memory_budget: 4g, max: 1}\n").unwrap();
        let b = worker_boxes(tmp.path()).unwrap();
        assert_eq!((b.memory_budget.as_deref(), b.max), (Some("4g"), 1));
        std::fs::write(tmp.path().join("config/local/worker/profile.yaml"), "boxes: {max: 0}\n").unwrap();
        assert!(worker_boxes(tmp.path()).is_err());
    }
```

Append inside `mod tests` of `crates/dat/src/worker/remote.rs`:

```rust
    #[tokio::test]
    async fn the_command_transport_runs_dat_worker_rpc() {
        let dat = crate::worker::testing::test_dat_exe();
        let (laptop, worker) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let _stop = crate::worker::testing::StopDaemon(worker.path().to_path_buf());
        let argv = vec![dat.display().to_string(), "--root".into(), worker.path().display().to_string(), "worker".into(), "rpc".into()];
        let r = RemoteExecutor::new("loop", laptop.path(), Transport::Command(argv), 1).unwrap().with_timing(fast());
        let exec: &dyn Executor = &r;
        // The worker's own git runs and fails: there is no such worktree yet.
        let e = exec.head(&worker.path().join("data/worktrees/K-1")).await.unwrap_err();
        assert!(format!("{e:#}").contains("git rev-parse HEAD"), "{e:#}");
        let pid: u32 = std::fs::read_to_string(laptop.path().join("data/workers/loop/rpc.pid")).unwrap().trim().parse().unwrap();
        assert!(pid > 0);
    }
```

- [ ] **Step 3: Run the tests to verify they fail**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat -- worker the_worker_owner`
Expected: compile error `cannot find function `worker_boxes``; once that compiles, `tests/worker_cli.rs` fails with `error: unrecognized subcommand 'worker'`.

- [ ] **Step 4: Write the stdio pipes**

Add `pub mod pipe;` to `crates/dat/src/worker/mod.rs` and create `crates/dat/src/worker/pipe.rs`:

```rust
//! Thin stdio ↔ unix-socket pipes (spec §4.1). `dat worker rpc` is what the laptop runs over
//! SSH: when SSH drops, only this pipe dies, the daemon and its ops carry on. `dat worker relay`
//! is the command of git's `ext::` URLs: it announces its tunnel, then pipes git's protocol.
//! Plain threads: the bytes are copied as they come, nothing is parsed.

use super::proto::{self, Msg};
use anyhow::{Context, Result};
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// `dat worker rpc`: connects to the daemon of `root`, starting it if it isn't running.
pub fn rpc(root: &Path) -> Result<()> {
    let sock = super::daemon::socket_path(root);
    let stream = match UnixStream::connect(&sock) {
        Ok(s) => s,
        Err(_) => {
            start_daemon(root)?;
            wait_for(&sock, Duration::from_secs(15), root)?
        }
    };
    pipe_stdio(stream)
}

/// `dat worker relay`: one git tunnel end. `GIT_PROTOCOL` is forwarded if git sets it (for
/// `ext::` it doesn't, so tunnels speak protocol v0).
pub fn relay(socket: &Path, id: &str) -> Result<()> {
    let mut s = UnixStream::connect(socket).with_context(|| format!("relay: connect {}", socket.display()))?;
    let header = proto::encode(&Msg::Relay { id: id.into(), git_protocol: std::env::var("GIT_PROTOCOL").unwrap_or_default() });
    s.write_all(format!("{header}\n").as_bytes())?;
    pipe_stdio(s)
}

/// Detached from this pipe's session (`setsid`), so it outlives SSH; output to daemon.log.
fn start_daemon(root: &Path) -> Result<()> {
    let dir = root.join("data/worker");
    std::fs::create_dir_all(&dir)?;
    let log = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("daemon.log"))?;
    Command::new("setsid").arg(std::env::current_exe()?).arg("--root").arg(root).args(["worker", "daemon"])
        .stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log)
        .spawn().context("start dat worker daemon (needs setsid, from util-linux)")?;
    Ok(())
}

fn wait_for(sock: &Path, limit: Duration, root: &Path) -> Result<UnixStream> {
    let since = Instant::now();
    loop {
        match UnixStream::connect(sock) {
            Ok(s) => return Ok(s),
            Err(e) if since.elapsed() >= limit => {
                anyhow::bail!("dat worker daemon did not come up ({e}); see {}", root.join("data/worker/daemon.log").display())
            }
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

/// stdin → socket on a thread, socket → stdout here; stdout is flushed on every read, since
/// git and the RPC both wait for partial lines.
fn pipe_stdio(stream: UnixStream) -> Result<()> {
    let mut up = stream.try_clone()?;
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut up);
        let _ = up.shutdown(Shutdown::Write);
    });
    let mut down = stream;
    let mut out = std::io::stdout().lock();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = match down.read(&mut buf) {
            Ok(0) | Err(_) => return Ok(()),
            Ok(n) => n,
        };
        out.write_all(&buf[..n])?;
        out.flush()?;
    }
}
```

- [ ] **Step 5: Write `daemon::run` and `worker_boxes`**

In `crates/dat/src/worker/daemon.rs`, change the executor import to
`use crate::executor::{Executor, GateKind, GateSpec, GitOp, JobSpec, LocalExecutor, WorktreeSpec};`, add
`use crate::profile::Boxes;`, and add after `spawn`:

```rust
/// `dat worker daemon`: one per worker root; a second one exits at once.
pub async fn run(root: &Path) -> Result<()> {
    let dir = root.join("data/worker");
    std::fs::create_dir_all(&dir)?;
    let lock = std::fs::File::create(dir.join("daemon.lock"))?;
    if lock.try_lock().is_err() {
        eprintln!("dat worker daemon already runs for {}", root.display());
        return Ok(());
    }
    std::fs::write(dir.join("daemon.pid"), std::process::id().to_string())?;
    // Before the socket exists, so no new op can race the old daemon's leftovers.
    let restarted = OpStore::new(root)?.fail_running()?;
    remove_stale(root, &restarted);
    let exec = Arc::new(LocalExecutor { root: root.to_path_buf(), boxes: worker_boxes(root)?, owned_only: true });
    let handle = spawn(root, &crate::worker::hostname(), exec, std::env::current_exe()?).await?;
    eprintln!("dat worker daemon: {} on {}", crate::worker::hostname(), socket_path(root).display());
    loop {
        tokio::time::sleep(Duration::from_secs(3600)).await;
        match handle.daemon.ops.cleanup(crate::db::now()) {
            Ok(ids) => {
                for id in ids {
                    if let Err(e) = handle.daemon.abandon(&id) {
                        eprintln!("abandon op {id}: {e:#}");
                    }
                }
            }
            Err(e) => eprintln!("op cleanup: {e:#}"),
        }
        let _held = &lock; // the lock lives as long as the daemon
    }
}

/// What a killed daemon leaves behind (its `ContainerCleanup`s never ran): this root's agent and
/// gate containers, all stale since no op runs yet, and the allowlists of the agent jobs it lost.
/// Only this root's: a loopback laptop shares the Docker and the allowlist dir.
fn remove_stale(root: &Path, restarted: &[(String, Meta)]) {
    let label = format!("label={}", crate::runner::root_label(root));
    if let Ok(out) = std::process::Command::new("docker").args(["ps", "-aq", "--filter", "label=dat.job", "--filter", &label]).output() {
        for id in String::from_utf8_lossy(&out.stdout).split_whitespace() {
            let _ = std::process::Command::new("docker").args(["rm", "-f", id]).output();
        }
    }
    for (id, meta) in restarted {
        if let Some(job) = meta.job.as_ref().filter(|j| crate::stack::valid_key(j)) {
            let _ = std::process::Command::new("docker").args(["rm", "-f", &format!("dat-{job}")]).output();
        }
        if let Some(key) = meta.proxy_key.as_ref().filter(|k| crate::stack::valid_key(k)) {
            let _ = std::fs::remove_file(root.join("data/proxy/allow").join(key));
        }
        eprintln!("op {id} ({}) failed: the daemon restarted", meta.op);
    }
}

/// The worker owner's box limits (spec §9): `boxes:` in `<root>/config/local/worker/profile.yaml`.
/// The laptop can't raise them.
pub fn worker_boxes(root: &Path) -> Result<Boxes> {
    let p = root.join("config/local/worker/profile.yaml");
    if !p.exists() {
        return Ok(Boxes::default());
    }
    let doc: serde_yaml::Value = serde_yaml::from_str(&std::fs::read_to_string(&p)?).with_context(|| p.display().to_string())?;
    let boxes: Boxes = match doc.get("boxes") {
        Some(b) => serde_yaml::from_value(b.clone()).with_context(|| format!("{}: boxes", p.display()))?,
        None => Boxes::default(),
    };
    boxes.check().with_context(|| format!("{}: boxes", p.display()))?;
    Ok(boxes)
}
```

- [ ] **Step 6: Wire up the CLI**

In `crates/dat/src/main.rs` make the root flag global:

```rust
    #[arg(long, env = "DAT_ROOT", global = true)]
    root: Option<PathBuf>,
```

Add to `enum Cmd`, after `Stack`:

```rust
    /// LAN worker processes (run on the worker; the laptop starts `rpc` over SSH).
    Worker {
        #[command(subcommand)]
        action: WorkerCmd,
    },
```

Add after `enum StackCmd`:

```rust
#[derive(Subcommand)]
enum WorkerCmd {
    /// Serve ops on data/worker/daemon.sock; started on demand by `rpc`.
    Daemon,
    /// Pipe stdio to the daemon socket, starting the daemon if needed.
    Rpc,
    /// git ext:: transport helper: pipes git's protocol into a dat tunnel socket.
    #[command(hide = true)]
    Relay {
        #[arg(long)]
        socket: PathBuf,
        #[arg(long)]
        id: String,
    },
}
```

In `main`, replace the first lines up to `let root = std::fs::canonicalize(&root)?;` with:

```rust
    let cli = Cli::parse();
    // git runs the relay inside a repository, which is no dat root: nothing to resolve.
    if let Cmd::Worker { action: WorkerCmd::Relay { socket, id } } = &cli.cmd {
        return worker::pipe::relay(socket, id);
    }
    // A worker root may not exist yet the first time the laptop connects.
    if let (Cmd::Worker { .. }, Some(r)) = (&cli.cmd, &cli.root) {
        std::fs::create_dir_all(r)?;
    }
    let bundle = |d: &std::path::Path| d.join("profiles/default/profile.yaml").is_file();
    let root = cli.root.clone()
        .or_else(dat_core::install::installed_root)
        .or_else(|| std::env::current_dir().ok().filter(|d| bundle(d)))
        .or_else(|| std::env::current_exe().ok()?.ancestors().find(|d| bundle(d)).map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."));
    let root = std::fs::canonicalize(&root)?;
    // A worker has no bundle, no DB and no profile.
    if let Cmd::Worker { action } = &cli.cmd {
        return match action {
            WorkerCmd::Daemon => worker::daemon::run(&root).await,
            WorkerCmd::Rpc => worker::pipe::rpc(&root),
            WorkerCmd::Relay { .. } => unreachable!("dispatched above"),
        };
    }
```

and add `Cmd::Worker { .. }` to the `unreachable!()` arm:

```rust
        Cmd::GitCredential { .. } | Cmd::PackageNew { .. } | Cmd::PackageCheck | Cmd::Worker { .. } => unreachable!(),
```

- [ ] **Step 7: Run the tests to verify they pass**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat`
Expected: two result lines, both `test result: ok.` with `0 failed`; the second one (`tests/worker_cli.rs`) says `2 passed`. Afterwards `ls target/debug/dat` exists.

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo run -q -p dat -- worker --help`
Expected: lists `daemon` and `rpc`, not `relay`.

- [ ] **Step 8: Commit**

```bash
git add crates/dat/src crates/dat/tests/worker_cli.rs
git commit -m "feat(worker): dat worker daemon, rpc and relay processes

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 8: Code sync through the RPC (git tunnel)

**Files:**
- Create: `crates/dat/src/worker/tunnel.rs`
- Modify: `crates/dat/src/worker/mod.rs` (`pub mod tunnel;`), `crates/dat/src/worker/daemon.rs` (tunnels, relay sessions, `sync_code` and `upload_pack` ops, chunk routing), `crates/dat/src/worker/remote.rs` (`sync_code`, `fetch_commits`), `crates/dat/src/worker/testing.rs` (`git`, `repo_with_commits`), `crates/dat/src/git.rs` (`update_ref`, `delete_ref`, `fsck_connectivity`)
- Test: `crates/dat/src/worker/tunnel.rs`, `crates/dat/src/worker/remote.rs`

**Interfaces:**
- Consumes: `Conn::{tunnels, subscribe, start_op, send, sender, unsubscribe}`, `RemoteExecutor::{call_once, conn, relay_exe}`, `remote::TUNNEL_CAP`, `daemon::Session`, `Daemon::emit`, `LocalExecutor::bare_repo`, `git::{valid_sha, check_branch}`, `testing::test_dat_exe`.
- Produces:
  - `tunnel::ext_url(argv: &[String]) -> String`, `tunnel::relay_argv(exe: &Path, socket: &Path, id: &str) -> Vec<String>`
  - `tunnel::fetch(dir: &Path, url: &str, refspecs: &[String], depth: Option<u32>) -> Result<()>` (async; `--no-tags --no-write-fetch-head`, `fetch.fsckObjects=true`, so neither side trusts the other's objects and the laptop's `fetch_all` stamp stays)
  - `tunnel::upload_pack_args(git_dir: &Path, show: &str) -> Vec<String>`: upload-pack advertising only refs under `show`, nothing reachable by bare SHA
  - `tunnel::export(git_dir, export, wants) -> Result<()>` / `tunnel::unexport(git_dir, export)`: `refs/dat-export/<export>/<sha>` for exactly the wants of one sync attempt, removed afterwards
  - `tunnel::{has_commit, init_bare, set_config, pump_out, pump_in}`; pumps use bounded channels (`daemon::OUT_CAP` messages out, `remote::TUNNEL_CAP` chunks in)
  - daemon ops `sync_code` (SyncSpec; event `{"tunnel": {"id", "git_protocol"}}`) and `upload_pack` (`{repo, branch, git_protocol}`; tunnel id = op id). A tunnel dies with the session that owns it or started its op; a bad chunk fails only its tunnel.
  - `RemoteExecutor::sync_code`: up to 3 attempts, each a new op (the previous one cancelled) with a fresh export; `fetch_commits`: fetch into `refs/dat-incoming/<key>`, connectivity check, then `refs/dat/run/<key>` (spec §11a); up to 3 attempts; `fetch_via(spec, refspecs)` (crate-internal, for the ref-restriction test)
  - `git::update_ref(dir, name, target)`, `git::delete_ref(dir, name)`, `git::fsck_connectivity(dir, sha)`
  - worker refs: `refs/dat-sync/<sha>` keeps synced commits reachable in the bare repo
  - Deviation to record in spec §11a: the laptop's upload-pack runs with `uploadpack.hideRefs` and per-attempt export refs instead of `allowReachableSHA1InWant`, so a worker can fetch only the commits it was sent.

- [ ] **Step 1: Write the failing tests**

Add `pub mod tunnel;` to `crates/dat/src/worker/mod.rs`. Append to `crates/dat/src/worker/testing.rs`:

```rust
/// `git -C dir args…`; panics on failure.
pub(crate) fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A repository on `master` with `n` commits; returns HEAD.
pub(crate) fn repo_with_commits(dir: &Path, n: usize) -> String {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "master"]);
    git(dir, &["config", "user.email", "t@example.invalid"]);
    git(dir, &["config", "user.name", "t"]);
    for i in 0..n {
        std::fs::write(dir.join("f"), i.to_string()).unwrap();
        git(dir, &["add", "f"]);
        git(dir, &["commit", "-qm", &format!("c{i}")]);
    }
    git(dir, &["rev-parse", "HEAD"])
}
```

Create `crates/dat/src/worker/tunnel.rs` with only:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::testing::{git, repo_with_commits};

    fn direct(args: Vec<String>) -> String {
        ext_url(&std::iter::once("git".to_string()).chain(args).collect::<Vec<_>>())
    }

    /// Loose plus packed objects of a repository.
    fn objects(dir: &Path) -> u64 {
        git(dir, &["count-objects", "-v"]).lines()
            .filter_map(|l| l.strip_prefix("count: ").or(l.strip_prefix("in-pack: ")))
            .map(|n| n.parse::<u64>().unwrap()).sum()
    }

    #[test]
    fn ext_urls_escape_spaces_and_percent_signs() {
        let argv = ["/a b/dat", "worker", "relay", "--id", "x%y"].map(String::from);
        assert_eq!(ext_url(&argv), "ext::/a% b/dat worker relay --id x%%y");
        assert_eq!(relay_argv(Path::new("/bin/dat"), Path::new("/s.sock"), "t1"), ["/bin/dat", "worker", "relay", "--socket", "/s.sock", "--id", "t1"]);
    }

    #[tokio::test]
    async fn the_first_fetch_is_shallow_and_later_ones_incremental() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let base = repo_with_commits(&src, 30);
        let git_dir = crate::git::common_dir(&src).unwrap();
        let bare = tmp.path().join("w.git");
        init_bare(&bare).unwrap();
        let laptop = direct(upload_pack_args(&git_dir, "refs/dat-export/e1/"));
        export(&git_dir, "e1", &[base.clone()]).unwrap();
        fetch(&bare, &laptop, &[format!("+refs/dat-export/e1/{base}:refs/dat-sync/{base}")], Some(20)).await.unwrap();
        unexport(&git_dir, "e1");
        assert!(has_commit(&bare, &base));
        assert_eq!(git(&bare, &["rev-list", "--count", &base]), "20");
        assert_eq!(git(&src, &["for-each-ref", "refs/dat-export"]), "", "exports are removed after the sync");
        std::fs::write(src.join("f"), "next").unwrap();
        git(&src, &["commit", "-qam", "next"]);
        let next = git(&src, &["rev-parse", "HEAD"]);
        let before = objects(&bare);
        export(&git_dir, "e2", &[next.clone()]).unwrap();
        let laptop = direct(upload_pack_args(&git_dir, "refs/dat-export/e2/"));
        fetch(&bare, &laptop, &[format!("+refs/dat-export/e2/{next}:refs/dat-sync/{next}")], Some(20)).await.unwrap();
        assert!(has_commit(&bare, &next));
        let added = objects(&bare) - before;
        assert!(added <= 6, "an incremental fetch sends the new commit's objects, not history again: {added} objects");
    }

    #[tokio::test]
    async fn the_laptop_shows_only_the_exported_commits() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let base = repo_with_commits(&src, 2);
        git(&src, &["checkout", "-qb", "secret"]);
        std::fs::write(src.join("secret"), "x").unwrap();
        git(&src, &["add", "secret"]);
        git(&src, &["commit", "-qm", "secret"]);
        let secret = git(&src, &["rev-parse", "HEAD"]);
        let git_dir = crate::git::common_dir(&src).unwrap();
        export(&git_dir, "e1", &[base.clone()]).unwrap();
        let bare = tmp.path().join("w.git");
        init_bare(&bare).unwrap();
        let laptop = direct(upload_pack_args(&git_dir, "refs/dat-export/e1/"));
        assert!(fetch(&bare, &laptop, &["+refs/heads/secret:refs/x".into()], None).await.is_err(), "branches are hidden");
        assert!(fetch(&bare, &laptop, &[format!("+{secret}:refs/x")], None).await.is_err(), "and not fetchable by commit");
        fetch(&bare, &laptop, &[format!("+refs/dat-export/e1/{base}:refs/dat-sync/{base}")], None).await.unwrap();
        assert!(has_commit(&bare, &base) && !has_commit(&bare, &secret));
    }

    #[tokio::test]
    async fn a_worker_shows_only_the_run_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let tip = repo_with_commits(&src, 2);
        let bare = tmp.path().join("w.git");
        init_bare(&bare).unwrap();
        let git_dir = crate::git::common_dir(&src).unwrap();
        export(&git_dir, "e1", &[tip.clone()]).unwrap();
        fetch(&bare, &direct(upload_pack_args(&git_dir, "refs/dat-export/e1/")), &[format!("+refs/dat-export/e1/{tip}:refs/heads/run")], None).await.unwrap();
        git(&bare, &["branch", "stray", &tip]);
        let dst = tmp.path().join("dst");
        repo_with_commits(&dst, 1);
        fetch(&dst, &direct(upload_pack_args(&bare, "refs/heads/run")), &["+refs/heads/*:refs/x/*".into()], None).await.unwrap();
        assert_eq!(git(&dst, &["for-each-ref", "--format=%(refname)", "refs/x"]), "refs/x/run");
    }
}
```

Append inside `mod tests` of `crates/dat/src/worker/remote.rs`:

```rust
    #[tokio::test]
    async fn code_syncs_to_the_worker_and_only_the_run_branch_comes_back() {
        use crate::executor::LocalExecutor;
        use crate::worker::testing::{git, repo_with_commits, test_dat_exe};
        use crate::worker::tunnel;
        let dat = test_dat_exe();
        let (laptop, worker) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let src = laptop.path().join("src");
        let base = repo_with_commits(&src, 25);
        git(&src, &["branch", "other"]);
        let local = LocalExecutor { root: worker.path().to_path_buf(), boxes: Default::default(), owned_only: true };
        let _d = daemon::spawn(worker.path(), "w", Arc::new(local), dat.clone()).await.unwrap();
        let r = RemoteExecutor::new("w", laptop.path(), Transport::Unix(socket_path(worker.path())), 1).unwrap()
            .with_timing(fast()).with_relay_exe(dat);
        let exec: &dyn Executor = &r;
        let sync = |want: &str| SyncSpec { repo: "calc".into(), wants: vec![want.into()], depth: 20,
            author_name: Some("Laptop User".into()), author_email: Some("me@example.invalid".into()), export: String::new(), source: src.clone() };

        exec.sync_code(&sync(&base)).await.unwrap();
        let bare = worker.path().join("data/repos/remote/calc.git");
        assert!(tunnel::has_commit(&bare, &base));
        assert_eq!(git(&bare, &["rev-list", "--count", &base]), "20", "the first fetch is shallow");
        assert_eq!(git(&bare, &["for-each-ref", "--format=%(refname)", "refs/heads"]), "", "no laptop branches on the worker");
        assert_eq!(git(&src, &["for-each-ref", "refs/dat-export"]), "", "the laptop's exports are gone");
        exec.sync_code(&sync(&base)).await.unwrap(); // already there: nothing travels
        std::fs::write(src.join("f"), "next").unwrap();
        git(&src, &["commit", "-qam", "next"]);
        let next = git(&src, &["rev-parse", "HEAD"]);
        exec.sync_code(&sync(&next)).await.unwrap();
        assert!(tunnel::has_commit(&bare, &next));

        let wt = exec.prepare_worktree(&WorktreeSpec { key: "K-1".into(), repo_name: "calc".into(), branch: "dat-K-1".into(),
            start: next.clone(), source: None }).await.unwrap();
        assert_eq!(wt, worker.path().join("data/worktrees/K-1"));
        std::fs::write(wt.join("agent.txt"), "work").unwrap();
        let c = exec.commit_all(&wt, "wip(lead): work").await.unwrap().unwrap();
        assert_eq!(git(&wt, &["log", "-1", "--format=%an <%ae>"]), "Laptop User <me@example.invalid>", "the laptop's identity");
        git(&bare, &["branch", "stray", &c]);

        let back = FetchSpec { repo: "calc".into(), key: "K-1".into(), branch: "dat-K-1".into(), source: src.clone() };
        assert_eq!(exec.fetch_commits(&back).await.unwrap().as_deref(), Some(c.as_str()));
        assert_eq!(git(&src, &["rev-parse", "refs/dat/run/K-1"]), c);
        let refs = git(&src, &["for-each-ref", "--format=%(refname)"]);
        assert!(!refs.contains("stray") && !refs.contains("dat-incoming"), "{refs}");
        // Even a wildcard refspec sees only the run branch: the worker hides the rest.
        r.fetch_via(&back, &["+refs/heads/*:refs/x/*".to_string()]).await.unwrap();
        assert_eq!(git(&src, &["for-each-ref", "--format=%(refname)", "refs/x"]), "refs/x/dat-K-1");
        // A failed fetch-back moves no ref.
        let missing = FetchSpec { branch: "no-such-branch".into(), ..back.clone() };
        assert!(exec.fetch_commits(&missing).await.is_err());
        assert_eq!(git(&src, &["rev-parse", "refs/dat/run/K-1"]), c);
    }
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat -- worker::tunnel code_syncs`
Expected: compile errors: `cannot find function `ext_url``, `no method named `fetch_via``.

- [ ] **Step 3: git helpers**

Append to `crates/dat/src/git.rs` before `#[cfg(test)]`:

```rust
pub fn update_ref(dir: &Path, name: &str, target: &str) -> Result<()> {
    git(dir, &["update-ref", name, target]).map(drop)
}

pub fn delete_ref(dir: &Path, name: &str) -> Result<()> {
    git(dir, &["update-ref", "-d", name]).map(drop)
}

/// Every object reachable from `sha` is present (spec §5: before `synced_sha` moves).
pub fn fsck_connectivity(dir: &Path, sha: &str) -> Result<()> {
    git(dir, &["fsck", "--connectivity-only", "--no-dangling", sha]).map(drop)
}
```

- [ ] **Step 4: Write `tunnel.rs`**

Put this above the tests in `crates/dat/src/worker/tunnel.rs`:

```rust
//! git's smart protocol through the RPC (spec §5). Both sides run plain git: the fetching side
//! uses an `ext::` URL whose command is `dat worker relay`, which pipes git's stdio into a dat
//! socket; the other side runs `git upload-pack`, showing only what the fetch may take. Bytes
//! travel as `chunk` messages. No bundles, and the worker never holds credentials or contacts a
//! forge. The tunnel speaks protocol v0: git sets no `GIT_PROTOCOL` for `ext::` commands.

use super::proto::Msg;
use anyhow::{ensure, Result};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

/// Bytes per chunk message, well under `proto::CHUNK_MAX`.
const PUMP_BUF: usize = 64 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(1800);

/// `ext::` URL running `argv` (git splits on spaces; `% ` is a space, `%%` a percent sign).
pub fn ext_url(argv: &[String]) -> String {
    let esc = |a: &String| a.replace('%', "%%").replace(' ', "% ");
    format!("ext::{}", argv.iter().map(esc).collect::<Vec<_>>().join(" "))
}

pub fn relay_argv(exe: &Path, socket: &Path, id: &str) -> Vec<String> {
    vec![exe.display().to_string(), "worker".into(), "relay".into(), "--socket".into(), socket.display().to_string(), "--id".into(), id.into()]
}

pub fn has_commit(git_dir: &Path, sha: &str) -> bool {
    crate::git::valid_sha(sha)
        && Command::new("git").arg("--git-dir").arg(git_dir).args(["cat-file", "-e", &format!("{sha}^{{commit}}")])
            .output().is_ok_and(|o| o.status.success())
}

pub fn init_bare(dir: &Path) -> Result<()> {
    if dir.join("HEAD").is_file() {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    let out = Command::new("git").args(["init", "-q", "--bare"]).arg(dir).output()?;
    ensure!(out.status.success(), "git init --bare {}: {}", dir.display(), String::from_utf8_lossy(&out.stderr).trim());
    Ok(())
}

pub fn set_config(git_dir: &Path, key: &str, value: &str) -> Result<()> {
    let out = Command::new("git").arg("--git-dir").arg(git_dir).args(["config", key, value]).output()?;
    ensure!(out.status.success(), "git config {key}: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(())
}

/// `refs/dat-export/<export>/<sha>` for each want: the only refs the laptop's upload-pack
/// shows for this sync attempt.
pub fn export(git_dir: &Path, export: &str, wants: &[String]) -> Result<()> {
    ensure!(crate::stack::valid_key(export), "invalid export id {export:?}");
    for w in wants {
        ensure!(crate::git::valid_sha(w), "{w:?} is not a commit id");
        let out = Command::new("git").arg("--git-dir").arg(git_dir).args(["update-ref", &format!("refs/dat-export/{export}/{w}"), w]).output()?;
        ensure!(out.status.success(), "export {w}: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

pub fn unexport(git_dir: &Path, export: &str) {
    let Ok(out) = Command::new("git").arg("--git-dir").arg(git_dir)
        .args(["for-each-ref", "--format=%(refname)", &format!("refs/dat-export/{export}/")]).output() else { return };
    for name in String::from_utf8_lossy(&out.stdout).lines() {
        let _ = Command::new("git").arg("--git-dir").arg(git_dir).args(["update-ref", "-d", name]).output();
    }
}

/// `git fetch` through `url` into `dir` (a bare repo or a checkout). Objects are checked on
/// arrival; FETCH_HEAD stays untouched (it is the laptop's `fetch_all` stamp).
pub async fn fetch(dir: &Path, url: &str, refspecs: &[String], depth: Option<u32>) -> Result<()> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.arg("-C").arg(dir)
        .args(["-c", "protocol.ext.allow=always", "-c", "fetch.fsckObjects=true", "fetch", "-q", "--no-tags", "--no-write-fetch-head"]);
    if let Some(d) = depth {
        cmd.arg(format!("--depth={d}")).arg("--update-shallow");
    }
    cmd.arg(url).args(refspecs).env("GIT_TERMINAL_PROMPT", "0").stdin(Stdio::null()).kill_on_drop(true);
    let out = tokio::time::timeout(FETCH_TIMEOUT, cmd.output()).await
        .map_err(|_| anyhow::anyhow!("git fetch through the worker tunnel timed out"))??;
    ensure!(out.status.success(), "git fetch through the worker tunnel: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(())
}

/// Arguments of `git` for one tunnel's upload-pack, advertising only refs under `show` (the
/// run branch on a worker, one attempt's exports on the laptop). Without
/// `allow*SHA1InWant`, nothing else can be asked for by commit. `hideRefs=refs/` doesn't cover
/// `HEAD`, which would leave the checked-out branch tip fetchable, so `HEAD` is hidden too.
/// `--strict`: `git_dir` is the git dir itself, no `.git` lookup.
pub fn upload_pack_args(git_dir: &Path, show: &str) -> Vec<String> {
    vec!["-c".into(), "uploadpack.hideRefs=refs/".into(), "-c".into(), "uploadpack.hideRefs=HEAD".into(),
        "-c".into(), format!("uploadpack.hideRefs=!{show}"),
        "upload-pack".into(), "--strict".into(), "--timeout=600".into(), git_dir.display().to_string()]
}

/// A local end's output as chunks of tunnel `id`, then an `eof` chunk. Waits while the
/// connection's queue is full.
pub async fn pump_out(id: String, mut r: impl AsyncRead + Unpin, out: mpsc::Sender<Msg>) {
    let mut buf = vec![0u8; PUMP_BUF];
    let mut seq = 0;
    loop {
        match r.read(&mut buf).await {
            Ok(0) | Err(_) => {
                let _ = out.send(Msg::chunk_eof(&id, seq)).await;
                return;
            }
            Ok(n) => {
                if out.send(Msg::chunk(&id, seq, &buf[..n])).await.is_err() {
                    return;
                }
                seq += 1;
            }
        }
    }
}

/// Chunks from the other side into a local end; `None` (or a dropped sender) closes it.
pub async fn pump_in(mut rx: mpsc::Receiver<Option<Vec<u8>>>, mut w: impl AsyncWrite + Unpin) {
    while let Some(Some(bytes)) = rx.recv().await {
        if w.write_all(&bytes).await.is_err() {
            return;
        }
        let _ = w.flush().await;
    }
    let _ = w.shutdown().await;
}
```

- [ ] **Step 5: Tunnels in the daemon**

In `crates/dat/src/worker/daemon.rs`:

Change the imports to `use super::proto::{self, Msg, SeqGate};`, add `use super::tunnel;`, `use crate::executor::SyncSpec;` (the executor import line from Task 7 stays), `use tokio::io::AsyncRead;` and `use std::process::Stdio;`.

Add after `struct Live`:

```rust
/// One git tunnel end on this worker: a relay socket (the worker's fetch) or upload-pack
/// (the laptop's fetch-back).
struct Tunnel {
    /// Bytes for the local end; `None` closes its input.
    to_local: mpsc::Sender<Option<Vec<u8>>>,
    /// The local end's output, pumped to the session that sends this tunnel's first chunk.
    from_local: Option<Box<dyn AsyncRead + Send + Unpin>>,
    owner: Option<u64>,
    /// The session that started the tunnel's op: the tunnel dies with it, owner or not.
    op_session: u64,
    seq_in: SeqGate,
}

#[derive(Deserialize)]
struct UploadArgs {
    repo: String,
    branch: String,
    #[serde(default)]
    git_protocol: String,
}
```

Add two fields to `struct Daemon`, after `live`:

```rust
    tunnels: Mutex<HashMap<String, Tunnel>>,
    /// Tunnel id → (the `sync_code` op whose git fetch will run the relay, its session).
    relays: Mutex<HashMap<String, (String, u64)>>,
```

and initialize them in `spawn`: `tunnels: Mutex::new(HashMap::new()), relays: Mutex::new(HashMap::new()),`.

Replace `fn end_session` with:

```rust
    fn end_session(&self, id: u64) {
        if let Some(tasks) = self.sessions.lock().unwrap().remove(&id) {
            tasks.iter().for_each(AbortHandle::abort); // the writer goes with the reader
        }
        // Tunnels never outlive their connection: both gits fail, the laptop starts a new op.
        self.tunnels.lock().unwrap().retain(|_, t| t.owner != Some(id) && t.op_session != id);
    }
```

In `session`, add a match arm after the `Msg::Hello` arm:

```rust
            Msg::Relay { id, git_protocol } => self.relay_session(id, git_protocol, r, w),
```

In `handle`, add an arm before `other =>`:

```rust
            Msg::Chunk { id, seq, b64, eof } => self.chunk_in(me, &id, seq, &b64, eof).await,
```

In `run_op`, add arms before `other =>`:

```rust
            "sync_code" => self.sync(&id, args(&op, a)?, owner.id).await?,
            "upload_pack" => self.upload_pack(&id, args(&op, a)?, owner).await?,
```

Add these methods to `impl Daemon`:

```rust
    /// A relay process git started for a `sync_code` fetch: register its tunnel and tell the
    /// laptop, which starts upload-pack and sends the first chunk.
    fn relay_session(&self, id: String, git_protocol: String, r: BufReader<OwnedReadHalf>, w: OwnedWriteHalf) -> Result<()> {
        let (op, op_session) = self.relays.lock().unwrap().remove(&id).with_context(|| format!("relay for unknown tunnel {id}"))?;
        let (tx, rx) = mpsc::channel(super::remote::TUNNEL_CAP);
        self.tunnels.lock().unwrap().insert(id.clone(), Tunnel {
            to_local: tx, from_local: Some(Box::new(r)), owner: None, op_session, seq_in: SeqGate::new(0),
        });
        tokio::spawn(tunnel::pump_in(rx, w));
        self.emit(&op, json!({"tunnel": {"id": id, "git_protocol": git_protocol}}))
    }

    /// A bad chunk fails its tunnel (and so the git using it), never the session.
    fn drop_tunnel(&self, id: &str, why: &str) {
        self.tunnels.lock().unwrap().remove(id);
        eprintln!("worker daemon: tunnel {id} dropped: {why}");
    }

    async fn chunk_in(&self, me: &Session, id: &str, seq: u64, b64: &str, eof: bool) {
        let data = if eof {
            None
        } else {
            match proto::unb64(b64) {
                Ok(d) => Some(d),
                Err(e) => return self.drop_tunnel(id, &format!("{e:#}")),
            }
        };
        let found = {
            let mut tunnels = self.tunnels.lock().unwrap();
            match tunnels.get_mut(id) {
                None => None,
                Some(t) => {
                    let fresh = t.seq_in.accept(seq);
                    if let Ok(true) = fresh {
                        if let Some(r) = t.from_local.take() {
                            t.owner = Some(me.id);
                            tokio::spawn(tunnel::pump_out(id.to_string(), r, me.tx.clone()));
                        }
                    }
                    Some((fresh, t.to_local.clone()))
                }
            }
        };
        match found {
            None if !eof => me.send(Msg::chunk_eof(id, 0)).await, // gone: stop the laptop's end
            None | Some((Ok(false), _)) => {}
            // Waits while the local end is behind: backpressure, through the socket, to the laptop.
            Some((Ok(true), tx)) => {
                let _ = tx.send(data).await;
            }
            Some((Err(e), _)) => self.drop_tunnel(id, &format!("{e:#}")),
        }
    }

    /// Laptop → worker (spec §5): fetch the wanted commits into the bare repo, by the export
    /// refs the laptop made for this attempt, through a tunnel to its upload-pack. Shallow at
    /// `depth` the first time; later fetches send only what git negotiates as missing.
    async fn sync(&self, op: &str, spec: SyncSpec, session: u64) -> Result<Value> {
        ensure!(spec.depth >= 1, "sync: depth must be at least 1");
        ensure!(crate::stack::valid_key(&spec.export), "sync: invalid export id {:?}", spec.export);
        for w in &spec.wants {
            commit_id(w)?;
        }
        let bare = LocalExecutor::new(&self.root, Default::default()).bare_repo(&spec.repo)?;
        tunnel::init_bare(&bare)?;
        // Commits made here carry the laptop user's identity, as local runs do (spec §11a).
        for (key, value) in [("user.name", &spec.author_name), ("user.email", &spec.author_email)] {
            if let Some(v) = value {
                tunnel::set_config(&bare, key, v)?;
            }
        }
        let missing: Vec<&String> = spec.wants.iter().filter(|w| !tunnel::has_commit(&bare, w)).collect();
        if missing.is_empty() {
            return Ok(json!({"fetched": 0}));
        }
        let tid = format!("{op}-t");
        self.relays.lock().unwrap().insert(tid.clone(), (op.to_string(), session));
        let url = tunnel::ext_url(&tunnel::relay_argv(&self.relay_exe, &socket_path(&self.root), &tid));
        let refspecs: Vec<String> = missing.iter().map(|w| format!("+refs/dat-export/{}/{w}:refs/dat-sync/{w}", spec.export)).collect();
        let fetched = tunnel::fetch(&bare, &url, &refspecs, Some(spec.depth)).await;
        self.relays.lock().unwrap().remove(&tid);
        self.tunnels.lock().unwrap().remove(&tid);
        fetched?;
        for w in &missing {
            ensure!(tunnel::has_commit(&bare, w), "sync: {w} still missing after the fetch");
        }
        Ok(json!({"fetched": missing.len()}))
    }

    /// Worker → laptop: upload-pack on the bare repo, showing only the run's branch; its
    /// stdio is tunnel `id` of the session that started the op.
    async fn upload_pack(&self, id: &str, a: UploadArgs, owner: Session) -> Result<Value> {
        let bare = LocalExecutor::new(&self.root, Default::default()).bare_repo(&a.repo)?;
        ensure!(bare.join("HEAD").is_file(), "repository {} was never synced to this worker", a.repo);
        crate::git::check_branch(&a.branch)?;
        let mut cmd = tokio::process::Command::new("git");
        cmd.args(tunnel::upload_pack_args(&bare, &format!("refs/heads/{}", a.branch)))
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
        if !a.git_protocol.is_empty() {
            cmd.env("GIT_PROTOCOL", &a.git_protocol);
        }
        let mut child = cmd.spawn().context("git upload-pack")?;
        let (tx, rx) = mpsc::channel(super::remote::TUNNEL_CAP);
        self.tunnels.lock().unwrap().insert(id.to_string(), Tunnel {
            to_local: tx, from_local: None, owner: Some(owner.id), op_session: owner.id, seq_in: SeqGate::new(0),
        });
        tokio::spawn(tunnel::pump_in(rx, child.stdin.take().context("upload-pack stdin")?));
        let pump = tokio::spawn(tunnel::pump_out(id.to_string(), child.stdout.take().context("upload-pack stdout")?, owner.tx.clone()));
        let status = child.wait().await;
        let _ = pump.await;
        self.tunnels.lock().unwrap().remove(id);
        let status = status?;
        ensure!(status.success(), "git upload-pack exited with {status}");
        Ok(Value::Null)
    }
```

- [ ] **Step 6: Code sync and fetch-back on the laptop**

In `crates/dat/src/worker/remote.rs` add `use super::tunnel;` and `use anyhow::ensure;`, and add after `forward_box`:

```rust
/// Serves one tunnel of a worker's fetch from this machine: upload-pack on `git_dir`, showing
/// only the refs under `show`.
fn serve_upload_pack(conn: &Arc<Conn>, id: &str, git_dir: &Path, show: &str, git_protocol: &str) -> Result<()> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.args(tunnel::upload_pack_args(git_dir, show))
        .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).kill_on_drop(true);
    if !git_protocol.is_empty() {
        cmd.env("GIT_PROTOCOL", git_protocol);
    }
    let mut child = cmd.spawn().context("git upload-pack")?;
    let (tx, rx) = mpsc::channel(TUNNEL_CAP);
    conn.tunnels.lock().unwrap().insert(id.to_string(), tx);
    tokio::spawn(tunnel::pump_in(rx, child.stdin.take().context("upload-pack stdin")?));
    let stdout = child.stdout.take().context("upload-pack stdout")?;
    let (conn, id) = (conn.clone(), id.to_string());
    tokio::spawn(async move {
        tunnel::pump_out(id.clone(), stdout, conn.sender()).await;
        let _ = child.wait().await;
        conn.tunnels.lock().unwrap().remove(&id);
    });
    Ok(())
}
```

Add to `impl RemoteExecutor`:

```rust
    /// Runs `git fetch` in the laptop's source through a tunnel to the worker's upload-pack of
    /// the run branch. One connection: a tunnel never resumes.
    pub(crate) async fn fetch_via(&self, spec: &FetchSpec, refspecs: &[String]) -> Result<()> {
        let tmp = tempfile::Builder::new().prefix("dat-tunnel-").tempdir()?;
        let sock = tmp.path().join("t.sock");
        let listener = tokio::net::UnixListener::bind(&sock)?;
        let id = runner::random_key()?;
        let url = tunnel::ext_url(&tunnel::relay_argv(&self.relay_exe, &sock, &id));
        let fetch = tunnel::fetch(&spec.source, &url, refspecs, None);
        let serve = async move {
            // Dropping the listener on any error makes the relay, and so git, fail at once.
            let (stream, _) = tokio::time::timeout(Duration::from_secs(60), listener.accept()).await
                .map_err(|_| anyhow::anyhow!("git did not start the relay"))??;
            let (r, w) = stream.into_split();
            let mut r = BufReader::new(r);
            let mut header = String::new();
            r.read_line(&mut header).await?;
            let Msg::Relay { id: got, git_protocol } = proto::decode(&header)? else { bail!("relay: unexpected header {header:?}") };
            ensure!(got == id, "relay for tunnel {got}, expected {id}");
            let conn = self.conn().await?;
            let (tx, rx) = mpsc::channel(TUNNEL_CAP);
            conn.tunnels.lock().unwrap().insert(id.clone(), tx);
            tokio::spawn(tunnel::pump_in(rx, w));
            let mut sub = conn.subscribe(&id);
            let result = async {
                let args = json!({"repo": spec.repo, "branch": spec.branch, "git_protocol": git_protocol});
                let started = conn.start_op(&id, "upload_pack", &args).await.context("lost the worker connection")?;
                if let Msg::Started { status, .. } = &started {
                    if let Some(e) = status.strip_prefix("error: ") {
                        bail!("worker {}: upload_pack: {e}", self.name);
                    }
                }
                tokio::spawn(tunnel::pump_out(id.clone(), r, conn.sender()));
                conn.send(Msg::Follow { id: id.clone(), from_seq: 0 }).await;
                loop {
                    match sub.recv().await {
                        Some(Msg::Result { err: Some(e), .. }) => return Err(remote_error(&self.name, &e)),
                        Some(Msg::Result { .. }) => return Ok(()),
                        Some(_) => {}
                        None => bail!("lost the worker connection during fetch-back"),
                    }
                }
            }.await;
            conn.tunnels.lock().unwrap().remove(&id);
            conn.unsubscribe(&id);
            result
        };
        let (fetched, served) = tokio::join!(fetch, serve);
        served?;
        fetched
    }

    /// The run branch into `refs/dat-incoming/<key>`; after the connectivity check it becomes
    /// `refs/dat/run/<key>` (spec §11a). The refspec is ours, so the worker can't move any other
    /// ref here.
    async fn fetch_once(&self, spec: &FetchSpec) -> Result<String> {
        let incoming = format!("refs/dat-incoming/{}", spec.key);
        let refspecs = [format!("+refs/heads/{}:{incoming}", spec.branch)];
        self.fetch_via(spec, &refspecs).await?;
        let sha = crate::git::rev_parse(&spec.source, &incoming)?;
        let checked = crate::git::fsck_connectivity(&spec.source, &sha);
        let _ = crate::git::delete_ref(&spec.source, &incoming);
        checked?;
        crate::git::update_ref(&spec.source, &format!("refs/dat/run/{}", spec.key), &sha)?;
        Ok(sha)
    }
```

Replace the interim `sync_code` and `fetch_commits` in `impl Executor for RemoteExecutor` with:

```rust
    fn sync_code<'a>(&'a self, spec: &'a SyncSpec) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let git_dir = crate::git::common_dir(&spec.source)?;
            let mut last = None;
            let mut stale: Option<String> = None;
            // A dropped transfer is retried as a new op: git discards partial packs (spec §5)
            // and a tunnel never outlives its connection.
            for _ in 0..3 {
                if let Some(old) = stale.take() {
                    let _ = self.cancel(&old).await;
                }
                let op = runner::random_key()?;
                let mut attempt = spec.clone();
                attempt.export = runner::random_key()?;
                tunnel::export(&git_dir, &attempt.export, &attempt.wants)?;
                let show = format!("refs/dat-export/{}/", attempt.export);
                let args = serde_json::to_value(&attempt)?;
                let r = self.call_once(&op, "sync_code", &args, |conn, data| {
                    if let Some(t) = data.get("tunnel") {
                        serve_upload_pack(conn, t["id"].as_str().unwrap_or_default(), &git_dir, &show, t["git_protocol"].as_str().unwrap_or_default())?;
                    }
                    Ok(())
                }).await;
                tunnel::unexport(&git_dir, &attempt.export);
                match r {
                    Ok(_) => return Ok(()),
                    Err(e) if !crate::worker::settled_err(&e) => return Err(e),
                    Err(e) => {
                        eprintln!("worker {}: code sync failed, retrying: {e:#}", self.name);
                        stale = Some(op);
                        last = Some(e);
                    }
                }
            }
            Err(last.expect("three attempts").context(format!("worker {}: code sync failed three times", self.name)))
        })
    }

    fn fetch_commits<'a>(&'a self, spec: &'a FetchSpec) -> BoxFut<'a, Option<String>> {
        Box::pin(async move {
            crate::git::check_branch(&spec.branch)?;
            crate::stack::check_key(&spec.key)?;
            let mut last = None;
            for _ in 0..3 {
                match self.fetch_once(spec).await {
                    Ok(sha) => return Ok(Some(sha)),
                    Err(e) if !crate::worker::settled_err(&e) => return Err(e),
                    Err(e) => {
                        eprintln!("worker {}: fetch-back failed, retrying: {e:#}", self.name);
                        last = Some(e);
                    }
                }
            }
            Err(last.expect("three attempts").context(format!("worker {}: fetch-back failed three times", self.name)))
        })
    }
```

- [ ] **Step 7: Run the tests to verify they pass**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat -- worker::tunnel code_syncs`
Expected: `test result: ok. 5 passed`.

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat`
Expected: both result lines `test result: ok.` with `0 failed`.

- [ ] **Step 8: Commit**

```bash
git add crates/dat/src
git commit -m "feat(worker): sync code and fetch commits back through a git tunnel

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 9: `workers:` config, the run's record, `dat start --on`

**Files:**
- Modify: `crates/dat/src/profile.rs` (`Worker`, `Profile.workers`, team-layer guard, `test_bundle`)
- Modify: `crates/dat/src/flow.rs` (`Ctx.worker/remote_op/synced_sha`, `RemoteOp`, `check_worker`, `pin_worker`, `App.remotes`, `App.settled`, `App::executor`, `App::remote`, test constructors)
- Modify: `crates/dat/src/main.rs` (`Start --on`, `Status` machine column, `App { remotes, settled }`)
- Test: `crates/dat/src/profile.rs`, `crates/dat/src/flow.rs`

**Interfaces:**
- Consumes: `RemoteExecutor::new`, `Transport::Command`.
- Produces:
  - `profile::Worker { ssh: Option<String>, root: String, jobs: usize, drain: bool, command: Option<Vec<String>> }`, `Worker::check(&self, name: &str) -> Result<()>`, `Worker::transport_argv(&self) -> Vec<String>`
  - `Profile.workers: BTreeMap<String, Worker>`; `profile::load` fails with "…: workers belong in config/local/<name>/profile.yaml …" if a team or default layer has `workers`
  - `#[cfg(test)] profile::test_bundle(root: &Path, local: &str, repos: &str)` (profile `t`)
  - `flow::RemoteOp { op, job, role, credential, outcome: Option<Outcome> }` (`outcome` is set when a restarted serve settled the op, Task 10); `Ctx.worker: Option<String>`, `Ctx.remote_op: Option<RemoteOp>`, `Ctx.synced_sha: Option<String>`
  - `flow::check_worker(profile: &Profile, worker: &str) -> Result<()>`, `flow::pin_worker(c: &Connection, key: &str, worker: &str) -> Result<()>` (event `placed` `{machine, reason}`)
  - `App.remotes: Mutex<HashMap<String, Arc<RemoteExecutor>>>`, `App::remote(&self, name) -> Result<Arc<RemoteExecutor>>`
  - `App.settled: Mutex<HashSet<String>>`: worker runs already settled since this serve started (used in Task 10)
  - `dat start <key> --on <worker>`; `dat status` prints the machine (`local` or the worker)

- [ ] **Step 1: Write the failing tests**

In `crates/dat/src/profile.rs`, add at module level (above `mod tests`):

```rust
/// A minimal bundle with profile `t`; `local` is its config/local/t/profile.yaml.
#[cfg(test)]
pub(crate) fn test_bundle(root: &Path, local: &str, repos: &str) {
    std::fs::create_dir_all(root.join("profiles/default")).unwrap();
    std::fs::write(root.join("profiles/default/profile.yaml"),
        "tracker: {kind: local, trigger_keyword: '@claude'}\nvcs_defaults: {branch: 'w-{{issue_key}}'}\nplan_review: {max_chunks: 3}\n").unwrap();
    std::fs::create_dir_all(root.join("profiles/t")).unwrap();
    std::fs::write(root.join("profiles/t/repos.yaml"), repos).unwrap();
    std::fs::create_dir_all(root.join("config/local/t")).unwrap();
    std::fs::write(root.join("config/local/t/profile.yaml"), local).unwrap();
}
```

and inside `mod tests`:

```rust
    #[test]
    fn workers_belong_in_the_local_layer() {
        let tmp = tempfile::tempdir().unwrap();
        test_bundle(tmp.path(), "{}\n", "{}\n");
        let entry = "workers:\n  desk: {ssh: mrc@desk-pc.lan, root: ~/dat-worker}\n";
        std::fs::write(tmp.path().join("profiles/t/profile.yaml"), entry).unwrap();
        let e = load(tmp.path(), "t").unwrap_err().to_string();
        assert!(e.contains("workers belong in config/local/t/profile.yaml"), "{e}");
        std::fs::remove_file(tmp.path().join("profiles/t/profile.yaml")).unwrap();
        std::fs::write(tmp.path().join("config/local/t/profile.yaml"), entry).unwrap();
        let p = load(tmp.path(), "t").unwrap();
        assert_eq!(p.workers["desk"].jobs, 3);
        std::fs::write(tmp.path().join("config/local/t/profile.yaml"), "workers:\n  desk: {ssh: nohost, root: ~/w}\n").unwrap();
        let e = format!("{:#}", load(tmp.path(), "t").unwrap_err());
        assert!(e.contains("workers.desk") && e.contains("user@host"), "{e}");
    }

    #[test]
    fn worker_entries_validate() {
        let w = |yaml: &str| serde_yaml::from_str::<Worker>(yaml).unwrap();
        assert!(w("{ssh: mrc@desk-pc.lan, root: ~/dat-worker}").check("desk-pc").is_ok());
        assert!(w("{ssh: mrc@10.0.0.5:2222, root: /srv/dat, jobs: 1}").check("lab").is_ok());
        assert!(w("{root: /tmp/w, command: [dat, worker, rpc, --root, /tmp/w]}").check("loop").is_ok());
        let bad = |yaml: &str, name: &str| w(yaml).check(name).unwrap_err().to_string();
        assert!(bad("{ssh: mrc@desk, root: ~/w}", "a b").contains("worker name"));
        assert!(bad("{root: ~/w}", "x").contains("ssh"));
        assert!(bad("{ssh: desk, root: ~/w}", "x").contains("user@host"));
        assert!(bad("{ssh: 'mrc@desk:99999', root: ~/w}", "x").contains("port"));
        assert!(bad("{ssh: mrc@-oProxyCommand=x, root: ~/w}", "x").contains("user@host"));
        assert!(bad("{ssh: mrc@desk, root: dat}", "x").contains("root"));
        assert!(bad("{ssh: mrc@desk, root: '~/my dat'}", "x").contains("root"));
        assert!(bad("{ssh: mrc@desk, root: ~/w, jobs: 0}", "x").contains("jobs"));
        assert!(serde_yaml::from_str::<Worker>("{ssh: a@b, root: /w, typo: 1}").is_err());
    }

    #[test]
    fn ssh_is_the_default_transport() {
        let w: Worker = serde_yaml::from_str("{ssh: 'mrc@desk-pc.lan:2222', root: ~/dat-worker}").unwrap();
        assert_eq!(w.transport_argv().join(" "),
            "ssh -o BatchMode=yes -o ServerAliveInterval=10 -o ServerAliveCountMax=2 -p 2222 mrc@desk-pc.lan dat worker rpc --root ~/dat-worker");
        let w: Worker = serde_yaml::from_str("{root: /tmp/w, command: [/bin/dat, worker, rpc, --root, /tmp/w]}").unwrap();
        assert_eq!(w.transport_argv(), ["/bin/dat", "worker", "rpc", "--root", "/tmp/w"]);
    }
```

In `crates/dat/src/flow.rs` `mod tests`, add a constructor helper and a test:

```rust
    fn test_app(root: &std::path::Path, profile: profile::Profile, conn: Connection) -> App {
        App {
            profile, tracker: Tracker::Local { dir: root.into() }, creds: vec![], agents: Default::default(),
            model_override: None, conn: Mutex::new(conn), running: Default::default(), sem: tokio::sync::Semaphore::new(1),
            active: Default::default(), reaping: Default::default(), remotes: Default::default(), settled: Default::default(), root: root.into(),
        }
    }

    #[tokio::test]
    async fn runs_pinned_to_a_worker_use_its_executor() {
        let tmp = tempfile::tempdir().unwrap();
        profile::test_bundle(tmp.path(), "workers:\n  desk: {ssh: mrc@desk-pc.lan, root: ~/dat-worker, jobs: 2}\n", "{}\n");
        let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
        let issue: Issue = serde_json::from_str(r#"{"key":"W-1","summary":"test"}"#).unwrap();
        enqueue(&conn, &issue, "test").unwrap();
        pin_worker(&conn, "W-1", "desk").unwrap();
        let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
        let (_, _, ctx) = app.load("W-1").unwrap();
        assert_eq!(ctx.worker.as_deref(), Some("desk"));
        assert_eq!(app.executor(&ctx).unwrap().worker(), Some("desk"));
        assert!(Arc::ptr_eq(&app.remote("desk").unwrap(), &app.remote("desk").unwrap()), "one connection manager per worker");
        assert_eq!(app.executor(&Ctx::default()).unwrap().worker(), None);
        let lost = Ctx { worker: Some("gone".into()), ..Default::default() };
        assert!(app.executor(&lost).err().unwrap().to_string().contains("config/local/t/profile.yaml"));
        assert!(check_worker(&app.profile, "gone").is_err() && check_worker(&app.profile, "desk").is_ok());
        app.db(|c| {
            let machine: String = c.query_row("SELECT json_extract(json, '$.machine') FROM events WHERE kind = 'placed'", [], |r| r.get(0))?;
            assert_eq!(machine, "desk");
            Ok(())
        }).unwrap();
    }
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat -- workers_belong worker_entries ssh_is runs_pinned`
Expected: compile errors: `cannot find type `Worker``, `struct `App` has no field named `remotes``.

- [ ] **Step 3: The `workers:` entry**

In `crates/dat/src/profile.rs` add to `struct Profile`, after `boxes`:

```rust
    /// LAN workers (spec §7.1); only in config/local/<profile>/profile.yaml.
    #[serde(default)]
    pub workers: BTreeMap<String, Worker>,
```

Add after `impl Boxes`:

```rust
/// A LAN worker this laptop can run issue-track runs on (spec §7.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Worker {
    /// `user@host[:port]`; required unless `command` is set.
    #[serde(default)]
    pub ssh: Option<String>,
    /// The dat root on the worker: absolute or `~/…`.
    pub root: String,
    /// Agent jobs at once on that worker.
    #[serde(default = "three")]
    pub jobs: usize,
    /// No new runs; existing runs finish (placement honours it, Plan 3).
    #[serde(default)]
    pub drain: bool,
    /// Instead of ssh: argv of a process speaking the RPC on stdio, e.g. a loopback
    /// `[dat, worker, rpc, --root, /tmp/w]`.
    #[serde(default)]
    pub command: Option<Vec<String>>,
}

fn three() -> usize {
    3
}

/// `user@host[:port]` → (`user@host`, port).
fn parse_ssh(s: &str) -> Result<(String, Option<u16>)> {
    let (user, rest) = s.split_once('@').with_context(|| format!("`ssh` {s:?}: use user@host[:port]"))?;
    let (host, port) = match rest.rsplit_once(':') {
        Some((h, p)) => (h, Some(p.parse::<u16>().ok().filter(|p| *p > 0).with_context(|| format!("`ssh` {s:?}: bad port"))?)),
        None => (rest, None),
    };
    let plain = |t: &str, extra: char| !t.is_empty() && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == extra);
    anyhow::ensure!(plain(user, '_') && plain(host, '.') && !host.starts_with('-') && !user.starts_with('-'), "`ssh` {s:?}: use user@host[:port]");
    Ok((format!("{user}@{host}"), port))
}

impl Worker {
    pub fn check(&self, name: &str) -> Result<()> {
        anyhow::ensure!(crate::stack::valid_key(name), "worker name {name:?}: use letters, digits, `-`, `_` and `.`");
        match (&self.ssh, &self.command) {
            (_, Some(c)) => anyhow::ensure!(!c.is_empty(), "`command` must not be empty"),
            (Some(s), None) => {
                parse_ssh(s)?;
            }
            (None, None) => anyhow::bail!("set `ssh: user@host[:port]`"),
        }
        // The root goes through the worker's login shell (ssh), so it stays shell-safe.
        let safe = |c: char| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '~');
        anyhow::ensure!(
            (self.root.starts_with('/') || self.root.starts_with("~/")) && self.root.chars().all(safe) && !self.root.split('/').any(|c| c == ".."),
            "`root` must be absolute or `~/…`, without spaces or shell characters: {:?}", self.root
        );
        anyhow::ensure!(self.jobs >= 1, "`jobs` must be at least 1");
        Ok(())
    }

    /// The transport (spec §4.1): ssh to `dat worker rpc` on the worker, or `command`.
    pub fn transport_argv(&self) -> Vec<String> {
        if let Some(c) = &self.command {
            return c.clone();
        }
        let (target, port) = parse_ssh(self.ssh.as_deref().unwrap_or_default()).unwrap_or_default();
        let mut a: Vec<String> = ["ssh", "-o", "BatchMode=yes", "-o", "ServerAliveInterval=10", "-o", "ServerAliveCountMax=2"]
            .map(String::from).to_vec();
        if let Some(p) = port {
            a.extend(["-p".into(), p.to_string()]);
        }
        a.extend([target, "dat".into(), "worker".into(), "rpc".into(), "--root".into(), self.root.clone()]);
        a
    }
}
```

In `load`, replace the first three lines of the body (`let dir = …; let mut doc = …; merge(&mut doc, layered(…)?.1);`) with:

```rust
    let dir = root.join("profiles").join(name);
    let (team, mine) = layered(root, name, "profile.yaml")?;
    let mut doc = read_yaml(&root.join("profiles/default/profile.yaml"))?;
    // Machine names and SSH targets are personal: never in a layer the team shares.
    for (layer, file) in [(&doc, "profiles/default/profile.yaml".to_string()), (&team, format!("profiles/{name}/profile.yaml"))] {
        anyhow::ensure!(layer.get("workers").is_none(), "{file}: workers belong in config/local/{name}/profile.yaml");
    }
    merge(&mut doc, mine);
```

and after `p.boxes.check().context("profile.yaml: boxes")?;` add:

```rust
    for (n, w) in &p.workers {
        w.check(n).with_context(|| format!("profile.yaml: workers.{n}"))?;
    }
```

- [ ] **Step 4: The run's record and the executor choice**

In `crates/dat/src/flow.rs`:

Add after `pub struct Ctx`'s `review` field (inside the struct):

```rust
    /// The worker that owns this run; `None` is this machine (spec §3.2). Set by `--on`.
    pub worker: Option<String>,
    /// The agent job running on the worker, so a restarted `dat serve` follows it again.
    pub remote_op: Option<RemoteOp>,
    /// The last checkpoint fetched back from the worker into `refs/dat/run/<key>`.
    pub synced_sha: Option<String>,
```

Add after `struct Ctx`:

```rust
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RemoteOp {
    pub op: String,
    pub job: String,
    pub role: String,
    pub credential: String,
    /// Set once a restarted `dat serve` followed the op to its end; the next call of `role`
    /// uses it instead of running the job again.
    pub outcome: Option<crate::runner::Outcome>,
}
```

Add a field to `struct App` after `reaping`:

```rust
    /// One connection manager per worker, made on first use.
    pub remotes: Mutex<HashMap<String, Arc<crate::worker::remote::RemoteExecutor>>>,
    /// Worker runs settled since this `dat serve` started (`settle_remote`, Task 10).
    pub settled: Mutex<HashSet<String>>,
```

Add after `fn enqueue_with_package`:

```rust
/// Rejects an unknown `--on` target before the run is enqueued.
pub fn check_worker(profile: &profile::Profile, worker: &str) -> Result<()> {
    anyhow::ensure!(profile.workers.contains_key(worker),
        "unknown worker {worker}: add it under `workers:` in config/local/{}/profile.yaml", profile.name);
    Ok(())
}

/// `dat start --on <worker>`: the run's machine, fixed before it first needs one (spec §3.2).
pub fn pin_worker(c: &Connection, key: &str, worker: &str) -> Result<()> {
    let ctx: String = c.query_row("SELECT ctx FROM issues WHERE key = ?1", [key], |r| r.get(0))?;
    let mut ctx: Ctx = serde_json::from_str(&ctx)?;
    ctx.worker = Some(worker.into());
    c.execute("UPDATE issues SET ctx = ?2 WHERE key = ?1", params![key, serde_json::to_string(&ctx)?])?;
    db::event(c, Some(key), None, "placed", &json!({"machine": worker, "reason": "dat start --on"}))
}
```

Replace `fn executor` with:

```rust
    /// The machine that owns this run (spec §3.1).
    pub(crate) fn executor(&self, ctx: &Ctx) -> Result<Arc<dyn Executor>> {
        match &ctx.worker {
            None => Ok(Arc::new(LocalExecutor::new(&self.root, self.profile.boxes.clone()))),
            Some(name) => Ok(self.remote(name)?),
        }
    }

    pub(crate) fn remote(&self, name: &str) -> Result<Arc<crate::worker::remote::RemoteExecutor>> {
        use crate::worker::remote::{RemoteExecutor, Transport};
        let w = self.profile.workers.get(name)
            .with_context(|| format!("worker {name} is not configured in config/local/{}/profile.yaml", self.profile.name))?;
        let mut remotes = self.remotes.lock().unwrap();
        if let Some(r) = remotes.get(name) {
            return Ok(r.clone());
        }
        let r = Arc::new(RemoteExecutor::new(name, &self.root, Transport::Command(w.transport_argv()), w.jobs)?);
        remotes.insert(name.into(), r.clone());
        Ok(r)
    }
```

Add `remotes: Default::default(), settled: Default::default(),` to the three `App { … }` literals in `flow.rs` tests (`disabled_packages_leave_existing_runs_untouched`, `closed_prs_finish_resumed_reviews_without_jobs_or_posts`, `stop_cancels_a_step_waiting_for_a_job_slot`).

- [ ] **Step 5: The CLI**

In `crates/dat/src/main.rs`, add `remotes: Default::default(), settled: Default::default(),` to the `flow::App { … }` literal in `Cmd::Serve`. Add to `Cmd::Start`, after `instructions`:

```rust
        /// Run on this LAN worker (an entry of `workers:` in config/local/<profile>/profile.yaml).
        #[arg(long)]
        on: Option<String>,
```

and replace the `Cmd::Start` arm with:

```rust
        Cmd::Start { key, package, subagents, instructions, on } => {
            let selection = packages::select(&root, &package, packages::Capability::Ticket, subagents)?;
            let profile = profile::load(&root, &profile::active_name(&root))?;
            anyhow::ensure!(profile.features().coding, "coding app package is disabled for this profile");
            if let Some(w) = &on { flow::check_worker(&profile, w)?; }
            let tracker = tracker::Tracker::connect(&root, &profile).await?;
            let issue = tracker.get(&key).await?;
            flow::enqueue_with_package(&conn, &issue, "manual", Some(selection), instructions.filter(|s| !s.trim().is_empty()))?;
            if let Some(w) = &on { flow::pin_worker(&conn, &key, w)?; }
            let place = on.map(|w| format!(" on {w}")).unwrap_or_default();
            println!("{key} handed to the team{place}; `dat serve` picks it up within seconds");
        }
```

Replace the `Cmd::Status` arm with:

```rust
        Cmd::Status => {
            let mut s = conn.prepare("SELECT key, state, repo, updated_at, json_extract(ctx, '$.worker') FROM issues ORDER BY created_at")?;
            let rows = s.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, i64>(3)?, r.get::<_, Option<String>>(4)?))
            })?;
            for r in rows {
                let (key, state, repo, at, worker) = r?;
                println!("{key:<12} {state:<14} {:<22} {:<12} {}s ago", repo.unwrap_or_default(), worker.unwrap_or_else(|| "local".into()), db::now() - at);
            }
        }
```

- [ ] **Step 6: Run the tests to verify they pass**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat`
Expected: both result lines `test result: ok.` with `0 failed`.

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo run -q -p dat -- start --help`
Expected: lists `--on <ON>`.

- [ ] **Step 7: Commit**

```bash
git add crates/dat/src
git commit -m "feat(workers): local-layer workers config and dat start --on

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 10: Remote runs in the issue track

The flow now syncs code before a worker creates the worktree, runs agent jobs as resumable
ops, fetches each checkpoint back into `refs/dat/run/<key>`, redoes a job the worker's restart
lost, settles a worker run after a `dat serve` restart before anything touches its worktree,
and pushes from `refs/dat/run/<key>`. The laptop never reaps, sweeps or resets a worker run's box
or worktree itself.

**Files:**
- Modify: `crates/dat/src/flow.rs` (`agent_job`, `handle`, `ensure_worktree`, `adopt_pr`, `untouched`, `pr_draft`, `ci_wait`, `recover`, `sweep_surviving_boxes`, `reap_boxes`; new `settle_remote`, `discard_work`, `start_point`, `checkpoint`, `fetch_back`, `publish`, `check_remote_repo`, `box_keep`)
- Modify: `crates/dat/src/git.rs` (`fresh_start`, `push_ref`, `config_get`)
- Modify: `crates/dat/src/worker/testing.rs` (`ScriptedExecutor`)
- Test: `crates/dat/src/flow.rs`, `crates/dat/src/git.rs`

**Interfaces:**
- Consumes: everything above; `WorkerRestarted`, `worker::settled_err`, `Executor::resume_job`, `RemoteOp.outcome`, `App.settled`.
- Produces:
  - `git::fresh_start(source: &Path, base: &str) -> Result<String>` (commit of `base` after fetching origin, if any), `git::push_ref(source: &Path, local_ref: &str, remote: &str) -> Result<()>`, `git::config_get(dir: &Path, key: &str) -> Option<String>`
  - `flow::check_remote_repo(name: &str, repo: &Repo, worker: &str) -> Result<()>` (refuses `files:`, `preload_images`, `setup_host`; spec §11a)
  - `flow::box_keep(rows: &[(String, String, Option<String>, i64)], now: i64) -> (HashSet<String>, BTreeMap<String, Vec<String>>)`: (key, state, worker, updated_at) → keys this machine keeps, and the workers to ask (those with an open run, or a run updated in the last 24 h) with the keys they keep
  - `App::settle_remote(&self, key, state, ctx: &mut Ctx) -> Result<()>` (first thing in `handle`), `App::discard_work`, `App::checkpoint(&self, key, ctx, exec: &dyn Executor, wt: &Path, message: &str)`, `App::fetch_back(&self, key, ctx, exec)`, `App::publish(&self, key, ctx, repo, exec)`
  - `ctx.remote_op` is cleared only on a verdict about the op (result, failure, restart), never on `WorkerLost`
  - events: `synced` `{sha, worker}`, `job_lost` `{job, role, error}`, `job_started` with `resumed: true` for a settled op
  - test-only `testing::ScriptedExecutor(pub LocalExecutor)`: real git and gates; agent jobs write `agent.txt` (the job id) and print `input.script_lines` lines `gap_ms` apart

- [ ] **Step 1: Write the failing tests**

Append to `crates/dat/src/worker/testing.rs`:

```rust
/// The real `LocalExecutor` for git and gates, but agent jobs that write `agent.txt` (holding
/// the job id) and print `input.script_lines` lines `input.gap_ms` apart instead of starting
/// Claude: the issue track can run on an in-process worker.
pub(crate) struct ScriptedExecutor(pub crate::executor::LocalExecutor);

impl Executor for ScriptedExecutor {
    fn worker(&self) -> Option<&str> {
        None
    }

    fn sync_code<'a>(&'a self, spec: &'a SyncSpec) -> BoxFut<'a, ()> {
        self.0.sync_code(spec)
    }

    fn fetch_commits<'a>(&'a self, spec: &'a FetchSpec) -> BoxFut<'a, Option<String>> {
        self.0.fetch_commits(spec)
    }

    fn prepare_worktree<'a>(&'a self, spec: &'a WorktreeSpec) -> BoxFut<'a, PathBuf> {
        self.0.prepare_worktree(spec)
    }

    fn restart<'a>(&'a self, wt: &'a Path, branch: &'a str, base: &'a str) -> BoxFut<'a, ()> {
        self.0.restart(wt, branch, base)
    }

    fn forget<'a>(&'a self, key: &'a str) -> BoxFut<'a, ()> {
        self.0.forget(key)
    }

    fn agent_job<'a>(&'a self, spec: JobSpec, _op: &'a str, on_line: LineSink<'a>) -> BoxFut<'a, Outcome> {
        Box::pin(async move {
            if let Some(wt) = &spec.worktree {
                std::fs::write(wt.join("agent.txt"), &spec.id)?;
            }
            let gap = spec.input["gap_ms"].as_u64().unwrap_or(0);
            for i in 0..spec.input["script_lines"].as_u64().unwrap_or(1) {
                let line = json!({"type": "assistant", "message": {"content": [{"type": "text", "text": format!("step {i}")}]}}).to_string();
                on_line(&line, &dat_core::stream::parse_line(&line));
                tokio::time::sleep(Duration::from_millis(gap)).await;
            }
            Ok(Outcome { output: Some(json!({"status": "done", "summary": "scripted"})), ..Default::default() })
        })
    }

    fn resume_job<'a>(&'a self, op: &'a str, job: &'a str, on_line: LineSink<'a>) -> BoxFut<'a, Outcome> {
        self.0.resume_job(op, job, on_line)
    }

    fn cancel<'a>(&'a self, op: &'a str) -> BoxFut<'a, ()> {
        self.0.cancel(op)
    }

    fn gate<'a>(&'a self, spec: &'a GateSpec, kind: GateKind, sink: crate::stack::Sink) -> BoxFut<'a, Vec<GateResult>> {
        self.0.gate(spec, kind, sink)
    }

    fn git<'a>(&'a self, wt: &'a Path, op: GitOp) -> BoxFut<'a, GitOut> {
        self.0.git(wt, op)
    }

    fn sweep<'a>(&'a self, key: &'a str, sink: crate::stack::Sink) -> BoxFut<'a, ()> {
        self.0.sweep(key, sink)
    }

    fn teardown<'a>(&'a self, key: &'a str) -> BoxFut<'a, ()> {
        self.0.teardown(key)
    }

    fn reap<'a>(&'a self, keep: Vec<String>) -> BoxFut<'a, Reaped> {
        self.0.reap(keep)
    }
}
```

Append inside `mod tests` of `crates/dat/src/git.rs`:

```rust
    #[test]
    fn a_fetched_run_ref_is_pushed_to_origin() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin.git");
        git(tmp.path(), &["init", "-q", "--bare", origin.to_str().unwrap()]).unwrap();
        let work = tmp.path().join("work");
        init_repo(&work, "main");
        std::fs::write(work.join("f"), "1").unwrap();
        let c = commit_all(&work, "one").unwrap().unwrap();
        git(&work, &["remote", "add", "origin", origin.to_str().unwrap()]).unwrap();
        git(&work, &["push", "-q", "origin", "main"]).unwrap();
        assert_eq!(fresh_start(&work, "main").unwrap(), c, "the commit origin's main points at");
        update_ref(&work, "refs/dat/run/K-1", &c).unwrap();
        push_ref(&work, "refs/dat/run/K-1", "dat-K-1").unwrap();
        assert_eq!(git(&origin, &["rev-parse", "refs/heads/dat-K-1"]).unwrap(), c);
        assert_eq!(config_get(&work, "user.name").as_deref(), Some("Test"));
        assert_eq!(config_get(&work, "no.such-key"), None);
    }
```

Append inside `mod tests` of `crates/dat/src/flow.rs`:

```rust
    #[test]
    fn box_keep_splits_this_machine_from_workers() {
        let now = 1_000_000;
        let row = |k: &str, s: &str, w: Option<&str>, at: i64| (k.to_string(), s.to_string(), w.map(String::from), at);
        let (local, workers) = box_keep(&[row("L-1", "CHUNKS", None, now), row("L-2", "PR_DRAFT", None, now),
            row("R-1", "PLANNING", Some("desk"), now), row("R-2", "DONE", Some("desk"), now - 60),
            row("R-3", "CI_WAIT", Some("lab"), now), row("R-4", "DONE", Some("old"), now - 3 * 86_400)], now);
        assert_eq!(local, HashSet::from(["L-1", "R-1", "R-2", "R-3", "R-4"].map(String::from)),
            "boxes of worker runs are never reaped here (a shared Docker would show them)");
        assert_eq!(workers, BTreeMap::from([("desk".to_string(), vec!["R-1".to_string()]), ("lab".to_string(), vec![])]),
            "a worker with only long-finished runs isn't asked");
    }

    #[test]
    fn workers_take_repos_without_files_host_images_or_host_setup() {
        let repo = |y: &str| serde_yaml::from_str::<profile::Repo>(y).unwrap();
        assert!(check_remote_repo("calcstack", &repo("vcs: local\nstack: {compose: c.yml, service: app}"), "desk").is_ok());
        assert!(check_remote_repo("calc", &repo("vcs: local\ncommands: {test: x}"), "desk").is_ok());
        let e = check_remote_repo("atlas", &repo("vcs: local\nstack: {compose: c.yml, service: app, files: [.env]}"), "desk").unwrap_err().to_string();
        assert!(e.contains("files") && e.contains("desk"), "{e}");
        assert!(check_remote_repo("atlas", &repo("vcs: local\nstack: {compose: c.yml, service: app, preload_images: [x]}"), "desk").is_err());
        assert!(check_remote_repo("web", &repo("vcs: local\ncommands: {setup_host: npm ci}"), "desk").unwrap_err().to_string().contains("setup_host"));
    }

    #[test]
    fn untouched_reads_the_synced_commit_on_a_worker() {
        let mut ctx = Ctx { worker: Some("desk".into()), worktree: Some("/elsewhere/K-1".into()), base_sha: Some("b".into()),
            synced_sha: Some("b".into()), ..Default::default() };
        assert!(App::untouched(&ctx));
        ctx.synced_sha = Some("c".into());
        assert!(!App::untouched(&ctx));
        ctx.synced_sha = None;
        assert!(App::untouched(&ctx));
    }

    fn transcript(laptop: &std::path::Path, job: &str) -> String {
        std::fs::read_to_string(laptop.join("data/jobs").join(job).join("stream.jsonl")).unwrap_or_default()
    }

    /// A laptop root with repo `calc` (local VCS) and worker `w`, served by an in-process
    /// daemon whose executor is real except for agent jobs (`ScriptedExecutor`).
    struct WorkerRun {
        laptop: tempfile::TempDir,
        worker: tempfile::TempDir,
        src: PathBuf,
        base: String,
        dat: PathBuf,
        daemon: Option<crate::worker::daemon::Handle>,
    }

    impl WorkerRun {
        async fn spawn_daemon(worker: &std::path::Path, dat: &std::path::Path) -> crate::worker::daemon::Handle {
            let local = LocalExecutor { root: worker.to_path_buf(), boxes: Default::default(), owned_only: true };
            crate::worker::daemon::spawn(worker, "w", Arc::new(crate::worker::testing::ScriptedExecutor(local)), dat.to_path_buf()).await.unwrap()
        }

        async fn new() -> WorkerRun {
            let dat = crate::worker::testing::test_dat_exe();
            let (laptop, worker) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let src = laptop.path().join("src");
            let base = crate::worker::testing::repo_with_commits(&src, 3);
            profile::test_bundle(laptop.path(), "workers:\n  w: {root: /unused, command: ['true']}\n",
                &format!("calc: {{vcs: local, source: '{}', base: master}}\n", src.display()));
            std::fs::write(laptop.path().join(".env"), "CLAUDE_TOKEN_C1=tok-test\n").unwrap();
            std::fs::create_dir_all(laptop.path().join("prompts")).unwrap();
            std::fs::write(laptop.path().join("prompts/lead.md"), "Lead.").unwrap();
            std::fs::write(laptop.path().join("lead.json"), "{}").unwrap();
            let daemon = Some(Self::spawn_daemon(worker.path(), &dat).await);
            WorkerRun { laptop, worker, src, base, dat, daemon }
        }

        /// A fresh `App` on the laptop root, as a (re)started `dat serve` makes it.
        fn app(&self) -> App {
            use crate::worker::remote::{RemoteExecutor, Timing, Transport};
            let ms = std::time::Duration::from_millis;
            let remote = RemoteExecutor::new("w", self.laptop.path(), Transport::Unix(crate::worker::daemon::socket_path(self.worker.path())), 1).unwrap()
                .with_relay_exe(self.dat.clone()).with_timing(Timing { base: ms(50), max: ms(200), give_up: ms(10_000) });
            let conn = db::open(&self.laptop.path().join("data/state.db")).unwrap();
            let mut app = test_app(self.laptop.path(), profile::load(self.laptop.path(), "t").unwrap(), conn);
            let mut lead = crate::worker::testing::agent();
            lead.workspace.mode = "rw".into();
            lead.prompt = self.laptop.path().join("prompts/lead.md");
            lead.output_schema = self.laptop.path().join("lead.json");
            app.agents.insert("lead".into(), lead);
            app.creds = vec![Credential { id: "c1".into(), kind: "subscription".into(), max_concurrent: 2, reserve_for_human: false, enabled: true }];
            app.remotes.lock().unwrap().insert("w".into(), Arc::new(remote));
            app
        }

        /// Run W-1 on the worker, with its worktree made.
        async fn started(&self, app: &App) -> Ctx {
            let issue: Issue = serde_json::from_str(r#"{"key":"W-1","summary":"test"}"#).unwrap();
            app.db(|c| enqueue(c, &issue, "test")).unwrap();
            let mut ctx = Ctx { repo: Some("calc".into()), worker: Some("w".into()), ..Default::default() };
            app.ensure_worktree("W-1", &mut ctx).await.unwrap();
            app.save_ctx("W-1", &ctx).unwrap();
            ctx
        }
    }

    #[tokio::test]
    async fn a_worker_run_syncs_code_runs_a_job_and_fetches_it_back() {
        let w = WorkerRun::new().await;
        let app = w.app();
        let mut ctx = w.started(&app).await;
        let wt = ctx.worktree.clone().unwrap();
        assert!(wt.starts_with(w.worker.path()), "the worktree lives on the worker: {}", wt.display());
        assert_eq!(ctx.base_sha.as_deref(), Some(w.base.as_str()));
        assert_eq!(ctx.synced_sha, ctx.base_sha);
        assert!(App::untouched(&ctx));

        let out = app.agent("W-1", &mut ctx, "lead", json!({})).await.unwrap();
        assert_eq!(out["summary"], "scripted");
        let job = out["_job"].as_str().unwrap().to_string();
        let synced = ctx.synced_sha.clone().unwrap();
        assert_ne!(synced, w.base);
        assert_eq!(crate::worker::testing::git(&w.src, &["rev-parse", "refs/dat/run/W-1"]), synced);
        assert_eq!(crate::worker::testing::git(&w.src, &["show", "refs/dat/run/W-1:agent.txt"]), job);
        assert!(ctx.remote_op.is_none());
        assert!(!App::untouched(&ctx));
        assert!(transcript(w.laptop.path(), &job).contains("step 0"), "the laptop has the worker's transcript");

        // A failed fetch-back leaves synced_sha where it was.
        let exec = app.executor(&ctx).unwrap();
        let mut broken = ctx.clone();
        broken.branch = Some("no-such-branch".into());
        assert!(app.fetch_back("W-1", &mut broken, &*exec).await.is_err());
        assert_eq!(broken.synced_sha.as_deref(), Some(synced.as_str()));

        let repo = app.repo(&ctx).unwrap().clone();
        exec.squash(&wt, &w.base, "feat: scripted").await.unwrap();
        app.publish("W-1", &mut ctx, &repo, &*exec).await.unwrap();
        assert_eq!(Some(crate::worker::testing::git(&w.src, &["rev-parse", "refs/heads/w-W-1"])), ctx.synced_sha);
        assert_eq!(crate::worker::testing::git(&w.src, &["log", "-1", "--format=%s", "refs/heads/w-W-1"]), "feat: scripted");
    }

    #[tokio::test]
    async fn a_restarted_serve_resumes_the_job_left_running_on_the_worker() {
        let w = WorkerRun::new().await;
        let app = w.app();
        let mut ctx = w.started(&app).await;
        let input = json!({"script_lines": 6, "gap_ms": 150});
        let job = {
            let mut fut = Box::pin(app.agent("W-1", &mut ctx, "lead", input.clone()));
            let job = loop {
                tokio::select! {
                    _ = &mut fut => panic!("the job ended before the simulated restart"),
                    _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
                }
                if let Some(r) = app.load("W-1").unwrap().2.remote_op {
                    if transcript(w.laptop.path(), &r.job).lines().count() >= 2 {
                        break r.job;
                    }
                }
            };
            std::mem::forget(fut); // a crash: no destructor runs, so the op isn't cancelled
            job
        };
        let app2 = w.app();
        let (state, _, mut ctx) = app2.load("W-1").unwrap();
        app2.settle_remote("W-1", state, &mut ctx).await.unwrap();
        assert!(ctx.remote_op.as_ref().is_some_and(|r| r.outcome.is_some()), "followed to its end");
        let out = app2.agent("W-1", &mut ctx, "lead", input).await.unwrap();
        assert_eq!(out["_job"], job.as_str(), "the settled outcome stands in for the call");
        assert_eq!(transcript(w.laptop.path(), &job).lines().count(), 6, "every line once");
        assert!(ctx.remote_op.is_none());
        assert_eq!(crate::worker::testing::git(&w.src, &["show", "refs/dat/run/W-1:agent.txt"]), job);
    }

    #[tokio::test]
    async fn a_daemon_restart_redoes_the_job_from_its_checkpoint() {
        let mut w = WorkerRun::new().await;
        let app = w.app();
        let mut ctx = w.started(&app).await;
        let daemon = w.daemon.take().unwrap();
        let (laptop, worker, dat) = (w.laptop.path().to_path_buf(), w.worker.path().to_path_buf(), w.dat.clone());
        let app_ref = &app;
        let restart = async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                if let Some(r) = app_ref.load("W-1").unwrap().2.remote_op {
                    if transcript(&laptop, &r.job).lines().count() >= 2 {
                        break;
                    }
                }
            }
            daemon.kill();
            WorkerRun::spawn_daemon(&worker, &dat).await
        };
        let (out, d2) = tokio::join!(app.agent("W-1", &mut ctx, "lead", json!({"script_lines": 8, "gap_ms": 150})), restart);
        w.daemon = Some(d2);
        let out = out.unwrap();
        let job = out["_job"].as_str().unwrap().to_string();
        app.db(|c| {
            let count = |kind: &str| c.query_row("SELECT COUNT(*) FROM events WHERE job_id = ?1 AND kind = ?2", params![job, kind], |r| r.get::<_, u32>(0));
            assert_eq!(count("job_started")?, 2, "started again after the restart");
            let lost: String = c.query_row("SELECT json_extract(json, '$.error') FROM events WHERE job_id = ?1 AND kind = 'job_finished' ORDER BY seq LIMIT 1", [&job], |r| r.get(0))?;
            assert_eq!(lost, "worker restarted");
            Ok(())
        }).unwrap();
        assert_eq!(crate::worker::testing::git(&w.src, &["show", "refs/dat/run/W-1:agent.txt"]), job);
    }
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat -- box_keep workers_take untouched_reads a_worker_run a_restarted_serve a_daemon_restart_redoes a_fetched_run_ref`
Expected: compile errors: `cannot find function `box_keep``, `cannot find function `fresh_start``, `no method named `publish``, `no method named `settle_remote``.

- [ ] **Step 3: git helpers**

Append to `crates/dat/src/git.rs` before `#[cfg(test)]`:

```rust
/// The commit `base` points at, fetched from origin first if the checkout has one: what a
/// worker syncs as a run's start point.
pub fn fresh_start(source: &Path, base: &str) -> Result<String> {
    let start = fetch_start(source, base)?;
    git(source, &["rev-parse", &format!("{start}^{{commit}}")])
}

/// Pushes a laptop ref (a worker run's `refs/dat/run/<key>`) to origin's `remote` branch.
pub fn push_ref(source: &Path, local_ref: &str, remote: &str) -> Result<()> {
    git(source, &["push", "-q", "--force-with-lease", "origin", &format!("{local_ref}:refs/heads/{remote}")]).map(drop)
}

pub fn config_get(dir: &Path, key: &str) -> Option<String> {
    git(dir, &["config", "--get", key]).ok().filter(|v| !v.is_empty())
}
```

- [ ] **Step 4: Helpers in `flow.rs`**

In `crates/dat/src/flow.rs`, extend the imports:

```rust
use crate::executor::{Executor, FetchSpec, GateKind, GateSpec, JobSpec, LocalExecutor, SyncSpec, WorktreeSpec, DEFAULT_HISTORY_DEPTH};
use std::path::{Path, PathBuf};
```

Add after `fn pin_worker`:

```rust
/// What workers can't run yet (spec §6 comes with Plan 2, and §11a): `files:` and host images
/// need this machine's checkout, and `setup_host` runs with this machine's Git and npm access.
pub(crate) fn check_remote_repo(name: &str, repo: &profile::Repo, worker: &str) -> Result<()> {
    if let Some(s) = &repo.stack {
        anyhow::ensure!(s.files.is_empty() && s.preload_images.is_empty(),
            "repository {name} uses `files:` or `preload_images`, which worker {worker} can't run yet; start it without --on");
    }
    anyhow::ensure!(repo.commands.setup_host.is_none(),
        "repository {name} has `setup_host`, which runs on the host with this machine's credentials, and workers never run commands on their host. \
         Move the setup to `setup:` (it runs in a container), with private credentials as a box's `files:`, or start it without --on");
    Ok(())
}

/// How long after a worker's last run finished the reaper still asks it to clean up.
const REAP_ASK_SECS: i64 = 86_400;

/// From (key, state, worker, updated_at) of every run: the box keys this machine's reaper keeps,
/// and the workers to ask, each with the keys whose boxes stay there. Worker runs are never
/// reaped here: on a Docker the laptop shares with a worker (loopback) their boxes look local.
pub(crate) fn box_keep(rows: &[(String, String, Option<String>, i64)], now: i64) -> (HashSet<String>, BTreeMap<String, Vec<String>>) {
    let mut local = HashSet::new();
    let mut workers: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (key, state, worker, updated) in rows {
        let live = parse_state(state).is_ok_and(needs_box);
        match worker {
            Some(w) => {
                local.insert(key.clone());
                if state != "DONE" || now - updated < REAP_ASK_SECS {
                    let keep = workers.entry(w.clone()).or_default();
                    if live {
                        keep.push(key.clone());
                    }
                }
            }
            None if live => {
                local.insert(key.clone());
            }
            None => {}
        }
    }
    (local, workers)
}
```

Add these methods to `impl App` (next to `sweep_box`):

```rust
    /// Drops uncommitted work in the run's worktree (a lost or stale job's), as `recover` does
    /// for runs on this machine.
    async fn discard_work(&self, key: &str, ctx: &Ctx, exec: &dyn Executor) -> Result<()> {
        if let Some(w) = ctx.worktree.clone() {
            self.sweep_box(key, ctx).await?;
            let head = exec.head(&w).await?;
            exec.reset_to(&w, &head).await?;
        }
        Ok(())
    }

    /// After a `dat serve` restart, before anything touches a worker run's worktree: follow the
    /// agent op it left running to its end (the next call of that role uses the outcome), or,
    /// with no op, drop uncommitted work. Once per run per serve, and only when there is an op or
    /// the state uses the worktree, so waiting runs don't need their worker.
    pub(crate) async fn settle_remote(&self, key: &str, state: IssueState, ctx: &mut Ctx) -> Result<()> {
        use IssueState::*;
        let pending = ctx.remote_op.as_ref().is_some_and(|r| r.outcome.is_none());
        let uses_worktree = ctx.worktree.is_some() && matches!(state, Planning | Chunks | CodeReview | Verify | PrDraft);
        if ctx.worker.is_none() || !(pending || uses_worktree) || self.settled.lock().unwrap().contains(key) {
            return Ok(());
        }
        let exec = self.executor(ctx)?;
        if let Some(r) = ctx.remote_op.clone().filter(|r| r.outcome.is_none()) {
            let mut cred = self.db(|c| db::cred_state(c, &r.credential))?;
            let out = exec.resume_job(&r.op, &r.job, &mut |_: &str, sig: &Signal| pool::apply(&mut cred, sig, db::now())).await;
            match out {
                Ok(o) => {
                    self.db(|c| db::save_cred_state(c, &cred))?;
                    ctx.remote_op = Some(RemoteOp { outcome: Some(o), ..r });
                }
                Err(e) if !crate::worker::settled_err(&e) => return Err(e),
                Err(e) => {
                    // The op is gone (a daemon restart, a cleaned-up op): its job is redone.
                    self.event(key, "job_lost", json!({"job": r.job, "role": r.role, "error": format!("{e:#}")}))?;
                    ctx.remote_op = None;
                    self.discard_work(key, ctx, &*exec).await?;
                }
            }
            self.save_ctx(key, ctx)?;
        } else if ctx.remote_op.is_none() {
            self.discard_work(key, ctx, &*exec).await?;
        }
        self.settled.lock().unwrap().insert(key.to_string());
        Ok(())
    }

    /// Commits the agent's work; for a worker run, also fetches it back (spec §5).
    async fn checkpoint(&self, key: &str, ctx: &mut Ctx, exec: &dyn Executor, wt: &Path, message: &str) -> Result<()> {
        exec.commit_all(wt, message).await?;
        self.fetch_back(key, ctx, exec).await
    }

    /// Worker runs: the run branch into this machine's `refs/dat/run/<key>`, then `synced_sha`.
    async fn fetch_back(&self, key: &str, ctx: &mut Ctx, exec: &dyn Executor) -> Result<()> {
        if exec.worker().is_none() {
            return Ok(());
        }
        let spec = FetchSpec {
            repo: ctx.repo.clone().context("repository name")?, key: key.into(), branch: ctx.branch.clone().context("branch")?,
            source: self.repo(ctx)?.source_path().context("repository checkout")?,
        };
        if let Some(sha) = exec.fetch_commits(&spec).await? {
            if ctx.synced_sha.as_ref() != Some(&sha) {
                self.event(key, "synced", json!({"sha": sha, "worker": exec.worker()}))?;
            }
            ctx.synced_sha = Some(sha);
            self.save_ctx(key, ctx)?;
        }
        Ok(())
    }

    /// Where a worktree starts or restarts: the branch itself here; for a worker, this
    /// machine's fresh commit of it, synced there first with the repository's base (a
    /// continued PR's diffs and merge bases need it) (spec §5).
    async fn start_point(&self, exec: &dyn Executor, name: &str, repo: &profile::Repo, branch: &str) -> Result<String> {
        if exec.worker().is_none() {
            return Ok(branch.to_string());
        }
        let source = repo.source_path().context("repository checkout")?;
        let sha = git::fresh_start(&source, branch)?;
        let mut wants = vec![sha.clone()];
        let base = repo.base_branch()?;
        if base != branch {
            let b = git::fresh_start(&source, &base)?;
            if b != sha {
                wants.push(b);
            }
        }
        let depth = repo.stack.as_ref().and_then(|s| s.history_depth).unwrap_or(DEFAULT_HISTORY_DEPTH);
        exec.sync_code(&SyncSpec {
            repo: name.into(), wants, depth,
            author_name: git::config_get(&source, "user.name"), author_email: git::config_get(&source, "user.email"),
            export: String::new(), source,
        }).await?;
        Ok(sha)
    }

    /// The squashed run branch where the PR expects it. Push and PR stay on this machine; a
    /// worker run's commits come from `refs/dat/run/<key>` (spec §3.1, §11a).
    async fn publish(&self, key: &str, ctx: &mut Ctx, repo: &profile::Repo, exec: &dyn Executor) -> Result<()> {
        let branch = ctx.branch.clone().context("branch")?;
        let remote = ctx.existing_pr.as_ref().and_then(|p| p["branch"].as_str()).unwrap_or(&branch).to_string();
        if exec.worker().is_none() {
            if repo.vcs != "local" {
                git::push(&Self::wt(ctx)?, &branch, &remote)?;
            }
            return Ok(());
        }
        self.fetch_back(key, ctx, exec).await?;
        let sha = ctx.synced_sha.clone().context("nothing was fetched back from the worker")?;
        let source = repo.source_path().context("repository checkout")?;
        if repo.vcs == "local" {
            // The local VCS reads PR branches from the source checkout.
            git::update_ref(&source, &format!("refs/heads/{branch}"), &sha)
        } else {
            git::push_ref(&source, &format!("refs/dat/run/{key}"), &remote)
        }
    }
```

- [ ] **Step 5: Agent jobs on a worker**

Replace `fn agent_job` with:

```rust
    /// `finalize`: tool-less follow-up that only turns a finished run's final
    /// report into the structured output.
    async fn agent_job(&self, key: &str, ctx: &mut Ctx, role: &str, mut input: Value, finalize: bool) -> Result<Value> {
        if let (Some(text), Some(obj)) = (&ctx.instructions, input.as_object_mut()) {
            obj.insert("requester_instructions".into(), json!(text));
        }
        let mut agent = match ctx.package.as_ref().map(|s| s.package(&self.root)).transpose()? {
            Some(p) if p.engine == crate::packages::Engine::SingleAgent =>
                p.agent(&self.root, role, ctx.package.as_ref().is_some_and(|s| s.subagents))?,
            _ => self.agents.get(role).with_context(|| format!("role {role} not configured"))?.clone(),
        };
        if let Some(model) = &self.model_override { agent.model = model.clone(); }
        if finalize {
            agent.tools = vec!["Read".into()]; // only for /job/input.json
            agent.subagents = false;
            agent.workspace = crate::config::Workspace { mode: "none".into(), ..Default::default() };
            agent.max_turns = 2;
        }
        if let (Ok(repo), Some(obj)) = (self.repo(ctx), input.as_object_mut()) {
            let c = &repo.commands;
            if (c.setup_host.is_some() || c.setup.is_some()) && agent.workspace.mode == "rw" && !finalize {
                obj.insert("dependencies".into(), json!("Your sandbox has no network, so you cannot install packages. \
                    To add, remove or upgrade a dependency, edit the manifest (package.json / composer.json) and keep going; \
                    do not stop as blocked for that. After your job the orchestrator installs dependencies on the host, \
                    which updates the lockfile and node_modules/vendor, then runs the gates. If a gate fails, you get another \
                    round with the new packages installed. Code against the new API as far as you can read it (e.g. from /refs)."));
            }
        }
        if let Ok(repo) = self.repo(ctx) {
            agent.workspace.readonly = agent.workspace.readonly.iter().map(|p| repo.expand(p)).collect();
            agent.workspace.writable = agent.workspace.writable.iter().map(|p| repo.expand(p)).collect();
        }
        let exec = self.executor(ctx)?;
        let remote = exec.worker().is_some();
        let wt = ctx.worktree.clone();
        // A worker has no clones of the profile's other repositories: no /refs there (spec §11a).
        let refs = if agent.workspace.mode == "none" || remote { vec![] } else { runner::refs(&self.root, &self.profile).await };
        let writes = agent.workspace.mode == "rw" || !agent.workspace.writable.is_empty();
        // `--max-jobs` limits this machine's jobs; a worker's `jobs:` limits its own.
        let _permit = if remote { None } else { Some(self.sem.acquire().await?) };
        // An op `settle_remote` followed to its end after a restart stands in for this call if the
        // role matches; anything else left of an op is stale.
        let mut settled: Option<(RemoteOp, crate::runner::Outcome)> = None;
        if let Some(mut r) = ctx.remote_op.take() {
            match r.outcome.take() {
                Some(out) if remote && r.role == role => settled = Some((r, out)),
                stale => {
                    if stale.is_none() {
                        exec.cancel(&r.op).await?;
                    }
                    self.discard_work(key, ctx, &*exec).await?;
                }
            }
            self.save_ctx(key, ctx)?;
        }
        let job_id = match &settled {
            Some((r, _)) => r.job.clone(),
            None => format!("{key}-{role}-{}", &runner::random_key()?[..8]),
        };
        // This machine's copy of input.json and the transcript (the app reads them here).
        runner::job_dir(&self.root, &job_id, &input)?;
        let (prompt, schema) = runner::load_prompt(&agent)?;

        let mut transient_left: u64 = 3;
        for _ in 0..=self.creds.len() + transient_left as usize {
            let checkpoint = match (&wt, writes) {
                (Some(w), true) => Some(exec.head(w).await?),
                _ => None,
            };
            let (cred_id, state, out) = match settled.take() {
                Some((r, out)) => {
                    let state = self.db(|c| db::cred_state(c, &r.credential))?;
                    self.db(|c| db::event(c, Some(key), Some(&job_id), "job_started",
                        &json!({"role": role, "credential": r.credential, "resumed": true})))?;
                    (r.credential, state, Ok(out))
                }
                None => {
                    let cred_id = {
                        let states: HashMap<_, _> = self.db(|c| {
                            self.creds.iter().map(|cr| Ok((cr.id.clone(), db::cred_state(c, &cr.id)?))).collect()
                        })?;
                        let mut running = self.running.lock().unwrap();
                        let Some(id) = pool::select(&self.creds, &states, &running, ctx.sticky.as_deref(), db::now())
                        else {
                            return Err(NoQuota.into());
                        };
                        *running.entry(id.clone()).or_default() += 1;
                        id
                    };
                    let reservation = RunningCredential { running: &self.running, id: cred_id.clone() };
                    let cred = self.creds.iter().find(|c| c.id == cred_id).unwrap();
                    let mut state = self.db(|c| db::cred_state(c, &cred_id))?;
                    state.last_used_at = Some(db::now());
                    self.db(|c| db::event(c, Some(key), Some(&job_id), "job_started", &json!({"role": role, "credential": cred_id})))?;
                    let spec = JobSpec {
                        id: job_id.clone(), agent: agent.clone(), prompt: prompt.clone(), schema: schema.clone(),
                        input: input.clone(), worktree: wt.clone(), token: cred.token(&self.root)?,
                        proxy_key: runner::random_key()?, refs: refs.clone(),
                    };
                    let op = runner::random_key()?;
                    if remote {
                        // Saved first: a restarted serve follows this op instead of starting over.
                        ctx.remote_op = Some(RemoteOp { op: op.clone(), job: job_id.clone(), role: role.into(), credential: cred_id.clone(), outcome: None });
                        self.save_ctx(key, ctx)?;
                    }
                    let out = exec.agent_job(spec, &op, &mut |_: &str, sig: &Signal| pool::apply(&mut state, sig, db::now())).await;
                    drop(reservation);
                    // Forget the op only on a verdict about it; a lost worker may still run it.
                    if remote && out.as_ref().err().is_none_or(|e| crate::worker::settled_err(e)) {
                        ctx.remote_op = None;
                        self.save_ctx(key, ctx)?;
                    }
                    (cred_id, state, out)
                }
            };
            let out = match out {
                // The worker's daemon restarted under the job: redo it from the checkpoint (spec §4.3).
                Err(e) if e.downcast_ref::<crate::worker::WorkerRestarted>().is_some() && transient_left > 0 => {
                    self.db(|c| {
                        db::save_cred_state(c, &state)?;
                        db::event(c, Some(key), Some(&job_id), "job_finished",
                            &json!({"role": role, "credential": cred_id, "error": "worker restarted"}))
                    })?;
                    if let (Some(w), true) = (&wt, writes) {
                        self.sweep_box(key, ctx).await?;
                        if let Some(sha) = &checkpoint {
                            exec.reset_to(w, sha).await?;
                        }
                    }
                    transient_left -= 1;
                    continue;
                }
                out => out?,
            };
            self.db(|c| {
                db::save_cred_state(c, &state)?;
                db::event(c, Some(key), Some(&job_id), "job_finished", &json!({
                    "role": role, "credential": cred_id, "error": out.error.as_ref().map(|e| format!("{e:?}")),
                    "timed_out": out.timed_out, "cost_usd": out.cost_usd, "tokens": out.tokens, "models": out.models, "output": out.output}))
            })?;
            // Every arm below runs host git on the worktree (commit_all or reset_to).
            if wt.is_some() && writes {
                self.sweep_box(key, ctx).await?;
            }
            match (&out.error, out.output) {
                (Some(ErrorKind::Quota | ErrorKind::Auth), _) => {
                    if let (Some(w), Some(sha)) = (&wt, &checkpoint) {
                        exec.reset_to(w, sha).await?;
                    }
                    ctx.sticky = None;
                }
                (Some(ErrorKind::Transient), _) if transient_left > 0 => {
                    if let (Some(w), Some(sha)) = (&wt, &checkpoint) {
                        exec.reset_to(w, sha).await?;
                    }
                    transient_left -= 1;
                    // ponytail: fixed linear backoff (30/60/90 s); exponential if outages run longer.
                    tokio::time::sleep(std::time::Duration::from_secs(30 * (3 - transient_left))).await;
                }
                (_, Some(output)) if !out.is_error && output["status"] == "blocked" => {
                    bail!("{role} blocked: {}", output["summary"].as_str().unwrap_or_default());
                }
                (_, Some(mut output)) if !out.is_error => {
                    if let (Some(w), true) = (&wt, writes) {
                        self.checkpoint(key, ctx, &*exec, w, &format!("wip({role}): {}", output["summary"].as_str().unwrap_or(""))).await?;
                    }
                    ctx.sticky = Some(cred_id);
                    output["_job"] = job_id.into(); // transcript: data/jobs/<id>/stream.jsonl
                    return Ok(output);
                }
                // Finished its work but ended with prose instead of the structured output:
                // keep the work, then ask (cheaply, no tools) for the output from its report.
                (None, None) if !out.is_error && !finalize && out.text.as_deref().is_some_and(|t| !t.trim().is_empty()) => {
                    if let (Some(w), true) = (&wt, writes) {
                        self.checkpoint(key, ctx, &*exec, w, &format!("wip({role}): work before structured output")).await?;
                    }
                    self.event(key, "finalize", json!({"role": role, "job": job_id}))?;
                    return Box::pin(self.agent_job(key, ctx, role, json!({
                        "note": "Your previous run did the job but ended without returning the structured output. \
                            Its final report is in `final_report`. Do not redo the work: return the structured output \
                            now, filled from that report.",
                        "final_report": out.text,
                    }), true)).await;
                }
                _ if out.max_turns && !finalize => {
                    if let (Some(w), true) = (&wt, writes) {
                        self.checkpoint(key, ctx, &*exec, w, &format!("wip({role}): ran out of turns")).await?;
                    }
                    return Err(OutOfTurns(role.into()).into());
                }
                _ => bail!("{role} failed (timed_out={}): {}", out.timed_out, out.text.unwrap_or_default()),
            }
        }
        Err(NoQuota.into())
    }
```

- [ ] **Step 6: The rest of the issue track**

At the top of `handle`, before the review-track check, add:

```rust
        // A worker run after a serve restart: settle its op or its worktree before anything else.
        self.settle_remote(key, state, ctx).await?;
```

In `ensure_worktree`, replace the block from `let exec = self.executor(ctx)?;` to `ctx.base_sha = Some(exec.head(&wt).await?);` with:

```rust
            let exec = self.executor(ctx)?;
            if let Some(worker) = exec.worker() {
                check_remote_repo(&name, &repo, worker)?;
            }
            let start = self.start_point(&*exec, &name, &repo, &start).await?;
            let wt = exec.prepare_worktree(&WorktreeSpec {
                key: key.into(), repo_name: name, branch: branch.clone(), start, source: Some(source),
            }).await?;
            ctx.base_sha = Some(exec.head(&wt).await?);
            if exec.worker().is_some() {
                ctx.synced_sha = ctx.base_sha.clone();
            }
```

In `adopt_pr`, replace the worktree block with:

```rust
        if let (Some(wt), Some(branch)) = (ctx.worktree.clone(), ctx.branch.clone()) {
            self.sweep_box(key, ctx).await?; // baseline gates may have started a box
            let exec = self.executor(ctx)?;
            let start = self.start_point(&*exec, name, &repo, &info.branch).await?;
            exec.restart(&wt, &branch, &start).await?;
            ctx.base_sha = Some(exec.head(&wt).await?);
            if exec.worker().is_some() {
                ctx.synced_sha = ctx.base_sha.clone();
            }
            ctx.baseline_ok = None;
        }
```

Replace `fn untouched` with:

```rust
    /// Nothing built or published yet: re-triaging loses no work.
    fn untouched(ctx: &Ctx) -> bool {
        ctx.pr.is_none() && match (&ctx.worktree, &ctx.base_sha) {
            (None, _) => true,
            // A worker's worktree is on another machine: its last fetched checkpoint tells.
            (Some(_), Some(base)) if ctx.worker.is_some() => ctx.synced_sha.as_ref().is_none_or(|s| s == base),
            (Some(w), Some(base)) => git::head(w).is_ok_and(|h| &h == base),
            _ => false,
        }
    }
```

In `pr_draft`, replace from `exec.squash(&wt, &base, &text("title")).await?;` through the `if repo.vcs != "local" { git::push(…)?; }` block with:

```rust
        exec.squash(&wt, &base, &text("title")).await?;
        self.publish(key, ctx, &repo, &*exec).await?;
        let branch = ctx.branch.clone().context("branch")?;
```

In `ci_wait`, replace `let head = self.executor(ctx)?.head(&Self::wt(ctx)?).await?;` with:

```rust
        // A worker run's PR carries what was fetched back; the worker may be off by now.
        let head = match &ctx.worker {
            Some(_) => ctx.synced_sha.clone().context("synced_sha")?,
            None => self.executor(ctx)?.head(&Self::wt(ctx)?).await?,
        };
```

In `recover`, replace the container cleanup (the first three statements) with:

```rust
        // This root's job containers (and unlabelled ones from older versions): a loopback worker
        // on the same Docker keeps its own.
        let ps = std::process::Command::new("docker")
            .args(["ps", "-a", "--filter", "label=dat.job", "--format", "{{.ID}} {{.Label \"dat.root\"}}"]).output()?;
        let own = crate::runner::root_label(&self.root);
        let own = own.trim_start_matches("dat.root=");
        for line in String::from_utf8_lossy(&ps.stdout).lines() {
            let (id, root) = line.split_once(' ').unwrap_or((line, ""));
            if root.is_empty() || root == own {
                let _ = std::process::Command::new("docker").args(["rm", "-f", id]).output();
            }
        }
```

and inside its `for ctx in ctxs` loop, after the features check:

```rust
            if ctx.worker.is_some() {
                continue; // settled on its first step (`settle_remote`)
            }
```

Replace `sweep_surviving_boxes` with:

```rust
    /// Boxes that outlived a serve restart may have left root-owned files that would make
    /// `recover`'s reset/clean fail. Best effort: a failure is logged, startup goes on.
    /// Worker runs' boxes are the worker's (a loopback worker shares this Docker).
    async fn sweep_surviving_boxes(&self) {
        let boxes = match crate::stack::list() {
            Ok(b) => b,
            Err(e) => return eprintln!("startup sweep: {e:#}"),
        };
        let remote: HashSet<String> = self.db(|c| {
            let mut s = c.prepare("SELECT key FROM issues WHERE json_extract(ctx, '$.worker') IS NOT NULL")?;
            let rows = s.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        }).unwrap_or_default();
        for b in boxes.into_iter().filter(|b| b.managed && b.running && !remote.contains(&b.key)) {
            if let Err(e) = crate::stack::sweep_now(&self.root, &b.key, &self.box_sink(&b.key)).await {
                eprintln!("startup sweep of {}: {e:#}", b.key);
            }
        }
    }
```

Replace `reap_boxes` with:

```rust
    /// Removes boxes whose run is DONE, gone, or in a state without gates; each worker reaps
    /// its own runs' boxes (and only this laptop's) on request.
    async fn reap_boxes(self: Arc<Self>) {
        use std::sync::atomic::Ordering;
        if self.reaping.swap(true, Ordering::SeqCst) { return; }
        // Cleared on drop, so a panic in a pass can't switch the reaper off for good.
        let _pass = ClearOnDrop(&self.reaping);
        let rows: Result<Vec<(String, String, Option<String>, i64)>> = self.db(|c| {
            let mut s = c.prepare("SELECT key, state, json_extract(ctx, '$.worker'), updated_at FROM issues")?;
            let rows = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        });
        let rows = match rows {
            Ok(r) => r,
            Err(e) => return eprintln!("box reaper: {e:#}"),
        };
        let (keep, workers) = box_keep(&rows, db::now());
        match crate::stack::reap(&self.root, |k| keep.contains(k), false).await {
            Ok((removed, failed)) => {
                for key in removed { let _ = self.event(&key, "box_down", json!({})); }
                // Retried with backoff (1, 2, 4 … 30 min); the event only when the error changes.
                for (key, err, changed) in failed {
                    eprintln!("box reaper: {key}: {err}");
                    if changed { let _ = self.event(&key, "box_teardown_failed", json!({"error": err})); }
                }
            }
            Err(e) => eprintln!("box reaper: {e:#}"),
        }
        for (name, keep) in workers {
            let reaped = match self.remote(&name) {
                Ok(r) => match tokio::time::timeout(std::time::Duration::from_secs(60), r.reap(keep)).await {
                    Ok(r) => r,
                    Err(_) => Err(anyhow::anyhow!("no answer within 60 s")),
                },
                Err(e) => Err(e),
            };
            match reaped {
                Ok(r) => {
                    for key in r.removed { let _ = self.event(&key, "box_down", json!({"worker": name})); }
                    for (key, err, changed) in r.failed {
                        eprintln!("box reaper on {name}: {key}: {err}");
                        if changed { let _ = self.event(&key, "box_teardown_failed", json!({"error": err, "worker": name})); }
                    }
                }
                Err(e) => eprintln!("box reaper on {name}: {e:#}"),
            }
        }
    }
```

- [ ] **Step 7: Run the tests to verify they pass**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat -- box_keep workers_take untouched_reads a_worker_run a_restarted_serve a_daemon_restart_redoes a_fetched_run_ref`
Expected: `test result: ok. 7 passed`.

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat`
Expected: both result lines `test result: ok.` with `0 failed`.

- [ ] **Step 8: Commit**

```bash
git add crates/dat/src
git commit -m "feat(flow): run issue-track work on a worker, push from refs/dat/run

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 11: Loopback e2e with fault injection (opt-in)

A real issue-track run of `calcstack` on a second dat root on this machine, through
`dat worker rpc`, with a calcstack box on the "worker". Both faults hit the lead's job, the
long one that writes the worktree: first the pipe is killed, then the daemon. Costs a few Haiku
jobs, so it runs only with `DAT_WORKER_E2E=1`.

**Files:**
- Create: `scripts/worker-loopback-e2e.sh`
- Modify: `.claude/skills/dat-sandbox-e2e/SKILL.md` (new section)

**Interfaces:**
- Consumes: `dat start --on`, `workers.<name>.command`, `data/workers/<name>/rpc.pid`, `<worker root>/data/worker/daemon.pid`, events `job_started`/`job_finished`/`box_up`, `refs/dat/run/<key>`, `ctx.synced_sha`.
- Produces: `scripts/worker-loopback-e2e.sh` (exit 0 = pass or skipped).

- [ ] **Step 1: Write the script**

Create `scripts/worker-loopback-e2e.sh` (then `chmod +x`):

```bash
#!/usr/bin/env bash
# Loopback e2e for LAN workers (spec §10): a calcstack issue-track run on a second dat root on
# this machine, reached through `dat worker rpc` instead of SSH. Faults, both during the lead's
# job: the pipe is killed (the job resumes, the transcript gets no duplicates), then the daemon
# is killed (the job is redone from its checkpoint). Runs Haiku agent jobs on your credentials.
set -euo pipefail
if [ "${DAT_WORKER_E2E:-}" != 1 ]; then
  echo "skipped: set DAT_WORKER_E2E=1 (runs Haiku agent jobs on your Claude credentials)"
  exit 0
fi
cd "$(dirname "$0")/.."
ROOT=$PWD
export CARGO_HOME=${CARGO_HOME:-/tmp/dat-cargo-home} DAT_PROFILE=e2e
cargo build -q -p dat
DAT=$ROOT/target/debug/dat
W=${DAT_WORKER_ROOT:-$(mktemp -d /tmp/dat-worker.XXXXXX)}
KEY=CALCW-$(date +%s)
LOCAL=$ROOT/config/local/e2e/profile.yaml
SRC=$ROOT/data/sandbox/calcstack
SERVE=

sql() { python3 -c 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); [print(*r, sep="\t") for r in c.execute(sys.argv[2], sys.argv[3:])]' "$ROOT/data/state.db" "$@"; }
die() { echo "FAIL: $*" >&2; exit 1; }
wait_for() { # <what> <seconds> <command…>
  local what=$1 secs=$2; shift 2
  for ((i = 0; i < secs; i++)); do "$@" && return 0; sleep 1; done
  die "timed out after ${secs}s waiting for $what"
}

cleanup() {
  [ -n "$SERVE" ] && kill "$SERVE" 2>/dev/null || true
  [ -f "$W/data/worker/daemon.pid" ] && kill "$(cat "$W/data/worker/daemon.pid")" 2>/dev/null || true
  if [ -f "$LOCAL.e2e-backup" ]; then mv "$LOCAL.e2e-backup" "$LOCAL"; else rm -f "$LOCAL"; fi
  [ "${KEEP:-}" = 1 ] && { echo "kept: worker root $W, run $KEY"; return; }
  sql "DELETE FROM events WHERE team_id = ?" "$KEY" >/dev/null
  sql "DELETE FROM inbox WHERE team_id = ?" "$KEY" >/dev/null
  sql "DELETE FROM issues WHERE key = ?" "$KEY" >/dev/null
  rm -f "data/local/issues/$KEY.yaml"
  git -C "$SRC" update-ref -d "refs/dat/run/$KEY" 2>/dev/null || true
  git -C "$SRC" branch -qD "e2e-$KEY" 2>/dev/null || true
  docker rm -f "dat-box-$KEY" "dat-egress-$KEY" >/dev/null 2>&1 || true
  rm -rf "$W"
}
trap cleanup EXIT

# Preconditions (see the dat-sandbox-e2e skill for recreating the calcstack sandbox).
[ -d "$SRC/.git" ] || die "missing $SRC: recreate it as in .claude/skills/dat-sandbox-e2e/SKILL.md (Stack box, step 1)"
docker info --format '{{json .Runtimes}}' | grep -q sysbox-runc || die "Sysbox is needed for the calcstack box"
opts=$(findmnt -no OPTIONS --target "$W")
[[ $opts == *nosuid* && $opts == *nodev* ]] || die "$W must be on a nosuid,nodev mount (set DAT_WORKER_ROOT)"
if pgrep -x dat >/dev/null; then echo "warning: another dat runs (the app's serve shares data/state.db; stop it)"; fi

# The worker root. One Docker serves both roots, so the one dat-proxy must read the laptop's
# allowlists: the worker's data/proxy is the laptop's (spec §11a).
mkdir -p "$W/data"
ln -sfn "$ROOT/data/proxy" "$W/data/proxy"

# The loopback worker, in the laptop's local layer only.
mkdir -p "$(dirname "$LOCAL")"
if [ -f "$LOCAL" ]; then
  grep -q '^workers:' "$LOCAL" && die "$LOCAL already has workers:; remove them for this test"
  cp "$LOCAL" "$LOCAL.e2e-backup"
fi
printf 'workers:\n  loop:\n    root: %s\n    command: [%s, worker, rpc, --root, %s]\n' "$W" "$DAT" "$W" >> "$LOCAL"

# Many small steps keep the lead's job running long enough for both faults.
mkdir -p data/local/issues
cat > "data/local/issues/$KEY.yaml" <<EOF
key: $KEY
summary: Add sub, mul and div to calcstack
description: |
  Repository: calcstack. In test.js, next to \`add\`, add \`sub\`, \`mul\` and \`div\` (div throws
  on a zero divisor), each with its own node:test case. Keep the existing tests. Work in small
  steps: read test.js, add one function and its test, run \`node --check test.js\`, then the next.
EOF

"$DAT" start "$KEY" --package opus-light --on loop
"$DAT" serve --model haiku > data/e2e-worker.log 2>&1 &
SERVE=$!

started_jobs() { sql "SELECT job_id FROM events WHERE team_id = ? AND kind = 'job_started' ORDER BY seq" "$KEY"; }
lead_job() { sql "SELECT job_id FROM events WHERE team_id = ? AND kind = 'job_started' AND json_extract(json, '$.role') = 'lead' ORDER BY seq" "$KEY" | head -1; }
lead_started() { [ -n "$(lead_job)" ]; }
lines() { wc -l < "$W/data/jobs/$1/stream.jsonl" 2>/dev/null || echo 0; }
lines_on_worker() { [ "$(lines "$1")" -ge "$2" ]; }
running() { [ -z "$(sql "SELECT 1 FROM events WHERE job_id = ? AND kind = 'job_finished'" "$1")" ]; }
finished() { [ -n "$(sql "SELECT 1 FROM events WHERE job_id = ? AND kind = 'job_finished' AND json_extract(json, '$.error') IS ?2" "$1" "$2")" ]; }
# The two transcripts match, or differ by one line: the documented edge of a kill between a
# line's write and its delivery (spec §4.3 applies events once per seq; the line itself is the gap).
same_transcript() {
  python3 - "$ROOT/data/jobs/$1/stream.jsonl" "$W/data/jobs/$1/stream.jsonl" <<'PY'
import sys
a, b = (open(p).read().splitlines() for p in sys.argv[1:3])
if a == b:
    sys.exit(0)
long, short = (a, b) if len(a) > len(b) else (b, a)
ok = len(long) == len(short) + 1 and any(long[:i] + long[i + 1:] == short for i in range(len(long)))
sys.exit(0 if ok else 1)
PY
}

# Fault 1: the pipe dies mid-job; the job resumes on a new pipe.
wait_for "the lead's job" 900 lead_started
JOB=$(lead_job)
wait_for "3 stream lines of $JOB on the worker" 300 lines_on_worker "$JOB" 3
running "$JOB" || die "$JOB finished before the pipe could be killed; rerun"
kill "$(cat "$ROOT/data/workers/loop/rpc.pid")"
echo "killed the pipe during $JOB"
SEEN=$(lines "$JOB")
wait_for "$JOB to go on after the reconnect" 300 lines_on_worker "$JOB" $((SEEN + 2))

# Fault 2: the daemon dies mid-job; the job is redone from its checkpoint.
running "$JOB" || die "$JOB finished before the daemon could be killed; rerun"
kill -9 "$(cat "$W/data/worker/daemon.pid")"
echo "killed the daemon during $JOB"
wait_for "$JOB to be redone after the restart" 300 finished "$JOB" "worker restarted"
[ "$(started_jobs | grep -c "^$JOB\$")" -ge 2 ] || die "$JOB was not started again"

# The run reaches the PR on the laptop.
state() { sql "SELECT state FROM issues WHERE key = ?" "$KEY"; }
reached_pr() { case "$(state)" in CI_WAIT|UAT|PR_READY|PR_MONITOR|DONE) return 0;; ESCALATED) die "escalated: $(sql "SELECT json_extract(ctx, '$.note') FROM issues WHERE key = ?" "$KEY")";; *) return 1;; esac; }
wait_for "the PR" 1800 reached_pr

[ -n "$(sql "SELECT 1 FROM events WHERE team_id = ? AND kind = 'box_up'" "$KEY")" ] || die "no box_up: the gates did not run in a box"
SYNCED=$(sql "SELECT json_extract(ctx, '$.synced_sha') FROM issues WHERE key = ?" "$KEY")
[ "$(git -C "$SRC" rev-parse "refs/dat/run/$KEY")" = "$SYNCED" ] || die "refs/dat/run/$KEY is not ctx.synced_sha"
[ "$(git -C "$SRC" rev-parse "refs/heads/e2e-$KEY")" = "$SYNCED" ] || die "e2e-$KEY was not published from refs/dat/run/$KEY"
grep -l "\"e2e-$KEY\"" data/local/prs/calcstack/*.json >/dev/null || die "no local PR record for e2e-$KEY"
[ -z "$(git --git-dir "$W/data/repos/remote/calcstack.git" remote)" ] || die "the worker's repository has a remote"
[ -z "$(git -C "$SRC" for-each-ref refs/dat-export)" ] || die "export refs were left in the laptop's checkout"
[ ! -e "$W/.env" ] || die "the worker root has an .env"
TOKEN=$(grep -m1 '^CLAUDE_TOKEN_' "$ROOT/.env" 2>/dev/null | cut -d= -f2- | tr -d '"' || true)
[ -z "$TOKEN" ] || ! grep -rqsF "$TOKEN" "$W/data/worker/ops" "$W/data/jobs" || die "a token reached the worker's disk"
for job in $(started_jobs | sort -u); do
  same_transcript "$job" || die "transcripts of $job differ by more than one line"
done
box_gone() { [ -z "$(docker ps -aq --filter "label=dat.box=$KEY")" ]; }
wait_for "the worker to reap the box" 180 box_gone

echo "PASS: $KEY ran on the loopback worker ($W), survived a dropped pipe and a daemon restart, and was published from refs/dat/run/$KEY"
```

- [ ] **Step 2: Check the script without spending quota**

Run: `bash -n scripts/worker-loopback-e2e.sh && scripts/worker-loopback-e2e.sh`
Expected: `skipped: set DAT_WORKER_E2E=1 (runs Haiku agent jobs on your Claude credentials)`, exit 0.

- [ ] **Step 3: Run it once for real**

Stop the app's `dat serve` first (`pkill -x dat-app`; the skill's gotcha about the shared DB applies).

Run: `DAT_WORKER_E2E=1 scripts/worker-loopback-e2e.sh`
Expected: `killed the pipe during …`, `killed the daemon during …`, then `PASS: CALCW-… ran on the loopback worker …`. On failure, rerun with `KEEP=1` and read `data/e2e-worker.log` and `<worker root>/data/worker/daemon.log`.

- [ ] **Step 4: Document it in the e2e skill**

Append to `.claude/skills/dat-sandbox-e2e/SKILL.md`:

```markdown
## LAN worker loopback
Checks that an issue-track run works on a worker (spec 2026-10-27-lan-workers-design.md §10),
with a second dat root on this machine instead of SSH. Needs everything the Stack box section
needs, plus `setsid` and `python3`. Costs a few Haiku jobs.
1. `DAT_WORKER_E2E=1 scripts/worker-loopback-e2e.sh` (without the variable it only prints
   `skipped`). It adds a `loop` worker (`command: [target/debug/dat, worker, rpc, --root <tmp>]`)
   to `config/local/e2e/profile.yaml` for the run and restores the file afterwards.
2. During the lead's job it kills the pipe (`data/workers/loop/rpc.pid`) and expects the job to
   go on, then kills the daemon (`<worker root>/data/worker/daemon.pid`) and expects
   `job_finished` with `error: worker restarted` and a rerun of the same job id.
3. Pass: the run reaches `CI_WAIT` or later, `box_up` was logged, `refs/dat/run/<key>` and
   `e2e-<key>` in `data/sandbox/calcstack` equal `ctx.synced_sha`, transcripts on both roots
   match (one line of difference is tolerated at a kill), no token is on the worker's disk, and
   the worker reaps the box.
4. `KEEP=1` keeps the worker root and the run's rows for debugging.
Gotchas: one Docker serves both roots, so the script links `<worker root>/data/proxy` to the
laptop's (the single `dat-proxy` reads allowlists there). Containers carry `dat.root`, so each
root removes only its own on restart.
```

- [ ] **Step 5: Commit**

```bash
git add scripts/worker-loopback-e2e.sh .claude/skills/dat-sandbox-e2e/SKILL.md
git commit -m "test(workers): opt-in loopback e2e with pipe and daemon faults

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

## Self-review

**Spec coverage (Plan 1 scope):**
- §3.1 Executor trait: Task 3 (trait, `LocalExecutor`, flow through `App::executor`). `capacity()` waits for Plan 3 (no caller yet). `forget` is implemented and tested; its caller (migration) is Plan 3. Signals reach the laptop's `stream.jsonl` and `pool::apply`: Tasks 6, 10.
- §3.2 run record: `ctx.worker`, `ctx.synced_sha`, plus `ctx.remote_op` (§4.3): Task 9. `dat status` gets the machine column in Task 9; `dat stack ls`'s moves to Plan 4 (§11a).
- §4.1 processes: daemon (setsid start on demand, 0600 socket in a 0700 dir, one per root, stale cleanup before binding), rpc pipe, relay, pluggable transport: Tasks 5–7. The systemd unit is Plan 4.
- §4.2 messages: Task 1. `busy` is Plan 3.
- §4.3 durability: op dirs with `status`/`events.jsonl`/`result`, no secrets (token-printing fake agent test), reconnect backoff, once per (op, seq), laptop restart through `ctx.remote_op` and `settle_remote` (in-process test), 24 h abandon / 7 d delete including worker job dirs, daemon restart → `WorkerRestarted` → redo from the checkpoint (in-process test): Tasks 4–7, 10.
- §4.4 limits: per-worker `jobs` on the laptop side, `--max-jobs` local-only (Task 10). The worker-side cap and `busy` are Plan 3. Several laptops share one daemon; each reaps only its own boxes (Task 5).
- §5 code sync: Tasks 8 and 10. Covered: depth 20 / `history_depth`, an incremental fetch (asserted), the base synced with a continued PR's start, fetch-back into `refs/dat/run/<key>` and the ref restriction both ways (the laptop shows only exports, the worker only the run branch). Objects are fsck'd on arrival with a connectivity check before `synced_sha`; a failed fetch-back moves nothing (tested). Push/PR run from the laptop.
- §7.1 `workers:` with validation and the local-layer guard: Task 9.
- §10: the loopback e2e with both faults, Haiku, opt-in, is Task 11. CI-safe coverage uses fake and scripted executors in Tasks 5, 6, 8 and 10. The flaky-network relay test is Plan 3 (header).
- §11a: the commit identity comes from the laptop (Task 8), `setup_host` is refused (Tasks 5, 10), there are no `/refs` on workers (Tasks 5, 10), the fetch-back ref is `refs/dat/run/<key>` (Tasks 8, 10, 11), the loopback shares Docker safely (Tasks 2, 3, 7, 10, 11), and the `dat stack ls` column is Plan 4.

**Review items addressed:**
- `refs/dat/run/<key>` is used everywhere.
- E0716: the refspecs and closures are bound before the futures that borrow them.
- Each end has separate reader and writer tasks, with bounded queues and tunnels.
- Per-client box owners.
- The daemon checks its trust boundary.
- The laptop's upload-pack shows only export refs.
- `fetch.fsckObjects` is on.
- `remote_op` is cleared only on a verdict.
- Stale containers and allowlists are cleaned before binding.
- Tunnel ops are never resumed, and tunnels die with their op's session.
- `settle_remote` runs at the start of `handle`.
- Tokens are blanked on both ends.
- The orphan pass spares kept keys, and a worker never touches another root's boxes.
- Added tests: resume after a laptop restart, and redo after a daemon restart.

Minor items:
- Name filters go after `--`.
- The duplicate import is gone.
- Fixed the profile.rs line number.
- The base commit is synced too.
- `--no-write-fetch-head` is added.
- The relay is dispatched before root resolution.
- The reaper asks only workers with recent runs.
- Incremental and hideRefs tests that fail without the fix.
- The verdict lock.
- Removed the `GIT_PROTOCOL` comment.
- Bad chunks fail only their tunnel.
- tokio `sync` is listed.
- The `result` file name.
- The job dir is cleaned with the op dir.
- The e2e tolerates a one-line difference and hits the lead's job.
- The runner refuses symlinks.

**Placeholder scan:** there are no TBDs or TODOs. The interim `bail!` bodies of `sync_code` and `fetch_commits` in Task 6 are real code, replaced in Task 8 Step 6.

**Type consistency:** the `Executor` method signatures (including `resume_job`) match across `LocalExecutor`, `RemoteExecutor`, `FakeExecutor` and `ScriptedExecutor`. The fields of `JobSpec`, `GateSpec`, `WorktreeSpec`, `SyncSpec` (with `export`) and `FetchSpec` match their uses in the daemon dispatch and the flow. These calls match their definitions everywhere:
- `daemon::spawn(root, name, exec, relay_exe)`
- `RemoteExecutor::new(name, root, transport, jobs)`
- `profile::test_bundle(root, local, repos)`
- `stack::reap(root, keep, owned_only)`
- `box_keep(rows, now)`
- `settle_remote(key, state, ctx)`

**Known limits, accepted for Plan 1:**
- Agent jobs on a worker get no `/refs` mounts. Plan 2 syncs them.
- A laptop crash between writing a transcript line and saving its seq can duplicate that one line after the restart. The e2e tolerates exactly that.
- `close_orphan_jobs` at serve start closes the `job_started` of a job that is then settled; the settled job logs a new `job_started` (`resumed: true`).
- A tunnel's reader waits on a slow local end, which delays other ops' events on that connection (backpressure instead of unbounded memory).
- A gate container whose daemon was killed leaves its allowlist file. The containers are removed by the root label; only gate allowlists, which have random names, remain.
- A worker skips the orphan network pass, so a box network left by a daemon killed mid-creation stays until its key's next teardown.
