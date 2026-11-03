# Run host selection, Plan 3: MCP on workers — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A Flow run placed on a LAN worker can use roles with MCP: prefetch-only roles first (3a), then roles that call MCP tools live (3b). The calls are tunnelled over the existing ssh worker RPC to this laptop's gateway. Policy (grants, tool lists, credentials, OAuth, audit) never leaves the laptop.

**Architecture:**
- **3a, prefetch.** `mcp_prepare` runs the prefetch on the laptop as today and puts the result in the job input. The input goes to the worker as a blob when it is over 1 MiB (Plan 2). A prefetch-only role gets no grant, no key and no MCP config, anywhere. The worker refusal now covers only roles with `mcp:` entries.
- **3b, live calls.** The worker runs a forwarder container, `dat-mcp-fwd-<root id>` (image `dat/mcp`, `forward` mode), on its job network. The agent posts to `http://dat-mcp-fwd-<root id>:8080/<server>`. The forwarder passes each HTTP request as one JSON line over `data/worker/mcp/fwd.sock` to the worker daemon. The daemon finds the route by the bearer key and sends `McpCall` on that route's laptop connection.
- **On the laptop.** The `RemoteExecutor`'s `Relay` checks the call against the op's grant and posts it to the gateway's agent listener, published on `127.0.0.1:8782`. It sends the answer back as `McpReply`.
- **Grant records.** The laptop keeps one per worker job in `data/mcp/worker/<id>.json`. The run records only the grant id (`RemoteOp.mcp_grant`). The grant file is written when the worker reports the job started. It is revoked on ack and on cancel, and restored before a resume.
- **Not stored.** `McpCall` and `McpReply` are messages, never op events. Nothing retries a call: a broken connection after the call was sent gives the agent an "outcome unknown" JSON-RPC error.

**Tech Stack:** Rust (tokio, serde, reqwest 0.13, axum 0.8 in `dat-mcp`, base64), bash for the e2e script. No new crates.

**Spec:** `docs/superpowers/specs/2026-11-02-run-host-selection-design.md`: §6.1 (Plan 3a) and §6.2 (Plan 3b), the delivery rows "3a" and "3b" in §8, and the MCP tests in §9. Plan 2's plan (`docs/superpowers/plans/2026-11-02-run-host-2-reviews-on-workers.md`) explains blobs (`blob_put`, `blob_get`, `BLOB_INLINE_MAX`), protocol 2 and the stale-image guard (`worker::stale`), which this plan builds on.

## Global Constraints

- **Lock order.** The settings lock comes before `App::db`, never the other way: no `settings_lock` call inside a `self.db(|c| …)` closure, and neither held across an `.await`.
- **Transactions.** Every read-then-write SQLite transaction is IMMEDIATE (`flow::write_tx`). A plain `unchecked_transaction` that SELECTs and then writes is a bug: under WAL it fails with `SQLITE_BUSY_SNAPSHOT`.
- **Host and state writes.** Each goes in the same transaction as its event (`host::set_host`, `App::save`). This plan writes no new host or state. `RemoteOp` (with its new `mcp_grant`) is saved by `save_ctx` before Start, as today.
- **Worker ops.** Every op is followed on its recorded worker (`RemoteOp.worker`). MCP restore and revoke act on that worker's `RemoteExecutor`.
- **Protocol.** `proto::VERSION` becomes **3**, once, in Task 3. Tasks 7–12 add to version 3 before any release. Laptop and worker are updated together with `dat worker setup <name> --restart`, as in Plan 2: the handshake refuses any other version. The stale-image guard covers `dat/mcp` for every run that can make live calls (Tasks 10 and 11).
- **Policy stays on the laptop.** Grants, tool lists, upstream config and credentials, OAuth and audit never leave it. A worker gets only `WorkerMcp { key, servers, endpoint }`, and the worker's daemon sets `endpoint` itself.
- **Ports.** The laptop opens no LAN port. MCP calls travel only over the existing ssh RPC. The gateway's **agent** listener is published on `127.0.0.1:8782 → 8080`. The host-control port `8781` (host token) is never used for worker traffic.
- **MCP traffic is never stored.** It stays out of the durable op event log, op results, `.seq` files and transcripts. Logs name IDs only (worker, op, request id, server): never the Authorization header, the key or a body. `Debug` of `McpCall`, `McpReply` and `WorkerMcp` hides them.
- **Key redaction.** The worker blanks the MCP key, like the model login, in every op event, result and error it sends or stores.
- **No retries or replay.** Neither side ever sends an MCP request again. A failure before the request left gives a "not made" JSON-RPC error (`NOT_MADE`). A failure after it left gives "outcome unknown" (`OUTCOME_UNKNOWN`).
- **Limits.**
  - **In flight:** at most 4 requests per job, enforced on the worker (per route) and on the laptop (per op).
  - **Bodies:** over 1 MiB (`proto::BLOB_INLINE_MAX`) they travel as blobs. 16 MiB (`dat_core::mcp::FWD_BODY_MAX`) is the hard cap.
  - **Deadlines:** the laptop waits for the gateway the server's `timeout_secs` + 30 s. The worker waits for the laptop at most 95 s (`mcp_fwd::REPLY_DEADLINE`).
- **Grant lifecycle.**
  - **Before Start:** recorded (record file + `RemoteOp.mcp_grant`).
  - **Live:** only from the worker's `{"mcp": "started"}` event, or the first call if that comes first. Expiry is that moment + `timeout_secs` + 300.
  - **Revoked:** on `ack` (a confirmed finish or failure) and on `cancel` (a stop, a stale op).
  - **Restored before `resume_job`:** with the same key, expiry and gateway budget. A new grant only ever goes to a new attempt.
- **The forwarder.**
  - **Name:** `dat-mcp-fwd-<root id>`, with that alias on `dat-agents`. It never takes the name or alias `dat-mcp`.
  - **Mount:** only `data/worker/mcp/`, read-only.
  - **Ensured:** idempotently at MCP job start. It is recreated for a new image only while no MCP route is live.
- **Commands:** `cargo test -p dat`, `cargo test -p dat-mcp`, `cargo test -p dat-core`, `cargo clippy --workspace` (no new warnings).
- **Commits:** conventional style, ending with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. No pushes from executors.

## Order

Tasks 1–2 are **3a**. They change no protocol and are landable and testable on their own: Task 2's e2e runs a prefetch-only role on a loopback worker. Tasks 3–13 are **3b**. Both ship in one PR.

## File structure

| File | Change |
|---|---|
| `crates/dat/src/mcp.rs` | `Gateway` trait + `Docker` (flow's seam); `AGENT_PORT`, `agent_endpoint`, `LAYOUT`, gateway layout check; `WorkerGrant` records (`worker_grant`, `bind_worker_grant`, `activate_worker_grant`, `revoke_worker_op`, `probe_grant`) and their sweep. |
| `crates/dat/src/flow.rs` | `App.gateway`; `mcp_prepare` returns no tools for prefetch-only roles; the worker refusal narrowed (3a) then removed (3b); `RemoteOp.mcp_grant`; worker grants; `images_ready(…, extra: &[&str])`; `settle_op` restores the grant first. |
| `crates/dat/src/main.rs` | `App { gateway, … }`. |
| `crates/core/src/mcp.rs` | `FwdRequest`, `FwdReply`, `FWD_SOCKET`, `FWD_BODY_MAX`, `FWD_LINE_MAX`, header allowlists, `rpc_error`, codes and texts. |
| `crates/dat/src/worker/proto.rs` | `VERSION = 3`; `McpCall`, `McpReply`; `Msg::McpCall`, `Msg::McpReply`. |
| `crates/dat/src/executor.rs` | `WorkerMcp`; `JobSpec.worker_mcp`; `Executor::mcp_restore`. |
| `crates/dat/src/runner.rs` | `McpJob { endpoint, grant }`, `McpJob::local`; the forwarder's URL and `NO_PROXY` in `docker_args`. |
| `crates/dat/src/worker/mcp_fwd.rs` (new) | Worker side: `Routes`, the forwarder socket, forwarder container args and `ensure_forwarder`, `check_worker_mcp`, the in-process probe. |
| `crates/dat/src/worker/mcp_relay.rs` (new) | Laptop side: `Relay` (register, started, revoke, answer). |
| `crates/dat/src/worker/daemon.rs` | `Daemon.mcp`; socket listener; `McpReply` and `Follow` rebinding; `end_session`; `agent_job` with `worker_mcp`; key redaction; `blob_get {"blob"}`; `mcp_probe` op. |
| `crates/dat/src/worker/remote.rs` | `Conn.relay`; `Conn::upload_blob`, `Conn::download_blob` (`put_blob`/`get_blob` use them); `RemoteExecutor.relay`, `with_mcp_endpoint`; register/started/revoke/restore; `mcp_probe`. |
| `crates/dat/src/worker/blobs.rs` | `store`. |
| `crates/dat/src/worker/{setup,stale,status}.rs` | `dat/mcp` in `SETUP_IMAGES`, prebuilt like `dat/proxy`; `needed` adds it for live MCP. |
| `crates/dat/src/worker/cli.rs` | `dat worker check`: an `MCP` row. |
| `crates/dat/src/worker/testing.rs` | `FakeGateway`, `FakeHttp`, `fwd_call`, `mcp_calls`; Fake/Scripted executors make MCP calls and write the worker's `input.json`. |
| `crates/mcp-gateway/src/{forward.rs (new),lib.rs,main.rs}` | `dat-mcp forward` and `dat-mcp probe`, branched before `State::load`. |
| `crates/mcp-gateway/tests/forward.rs` (new) | Forward mode against a fake daemon socket. |
| `scripts/worker-mcp-loopback-e2e.sh` (new) | Prefetch-only role (Task 2), then a live call (Task 13), on a loopback worker. |
| `docs/MANUAL.md`, `docs/HOW_IT_WORKS.md` | MCP on workers, protocol 3, port 8782, `dat/mcp` on workers. |

Line numbers are from `main` at af3c47e. Find code by name, not by line.

---

### Task 1: prefetch-only roles run on workers (3a)

**Files:**
- Modify: `crates/dat/src/mcp.rs`, `crates/dat/src/flow.rs` (`App`, `agent_job`, `mcp_prepare`, `test_app` and the other `App { … }` literals in tests), `crates/dat/src/main.rs` (`flow::App { … }` in `serve`), `crates/dat/src/worker/testing.rs`, `docs/MANUAL.md` (§10 "Workers")

**Interfaces:**
- Produces:
  - `mcp::Gateway` (trait, `Send + Sync`):
    - `ready<'a>(&'a self, root: &'a Path, cfg: &'a GatewayConfig, need: &'a [&'a String]) -> BoxFut<'a, BTreeMap<String, String>>`
    - `prefetch<'a>(&'a self, root: &'a Path, cfg: &'a GatewayConfig, set: &'a str, job: &'a str, role: &'a str) -> BoxFut<'a, Value>`
  - `mcp::Docker` (the real one); `App.gateway: Arc<dyn mcp::Gateway>`
  - `App::mcp_prepare(&self, agent, job_id, input) -> Result<Option<(GatewayConfig, BTreeMap<String, Vec<String>>)>>`: the loaded config and the live-call tools; `Ok(None)` for a prefetch-only role (it still prefetches into `input`). Callers never load `mcp.yaml` a second time
  - `testing::FakeGateway::new(prefetch: Value) -> FakeGateway`, `.prefetches() -> Vec<(String, String, String)>` (set, job, role)
  - `ScriptedExecutor` writes the job's input to `<worker root>/data/jobs/<id>/input.json`, as the real executor does

- [ ] **Step 1: write the failing tests.** In `flow.rs` tests, next to `an_mcp_role_is_refused_on_a_worker`, add a helper to `WorkerRun`:

```rust
/// `profiles/t/mcp.yaml`: server `loki` (tools `q`, `l`) and prefetch set `snap`.
fn mcp_yaml(&self) {
    std::fs::write(self.laptop.path().join("profiles/t/mcp.yaml"),
        "servers:\n  loki:\n    url: http://x\n    timeout_secs: 20\n    tools: {q: {read_only: true}, l: {read_only: true}}\nprefetch:\n  snap: [{as: a, server: loki, tool: q}]\n").unwrap();
}
```

Then the tests:

```rust
#[tokio::test]
async fn a_prefetch_only_role_runs_on_a_worker_with_its_prefetch_in_the_input() {
    let w = WorkerRun::new().await;
    w.mcp_yaml();
    let mut app = w.app();
    let fake = Arc::new(crate::worker::testing::FakeGateway::new(json!({"a": {"lines": ["boom"]}})));
    app.gateway = fake.clone();
    let mut ctx = w.started(&app).await;
    app.agents.get_mut("lead").unwrap().prefetch = Some("snap".into());
    let out = app.agent("W-1", &mut ctx, "lead", json!({"script_lines": 1})).await.unwrap();
    let job = out["_job"].as_str().unwrap();
    let read = |root: &std::path::Path| -> Value {
        serde_json::from_str(&std::fs::read_to_string(root.join("data/jobs").join(job).join("input.json")).unwrap()).unwrap()
    };
    assert_eq!(read(w.worker.path())["mcp_prefetch"], json!({"a": {"lines": ["boom"]}}), "the worker's job got the prefetch");
    assert_eq!(read(w.laptop.path())["mcp_prefetch"], read(w.worker.path())["mcp_prefetch"]);
    assert_eq!(fake.prefetches(), vec![("snap".to_string(), job.to_string(), "lead".to_string())]);
    let grants = w.laptop.path().join("data/mcp/grants");
    assert_eq!(std::fs::read_dir(&grants).map_or(0, |d| d.count()), 0, "a prefetch-only role gets no grant");
}

#[tokio::test]
async fn a_prefetch_over_one_mib_goes_to_the_worker_as_a_blob() {
    let w = WorkerRun::new().await;
    w.mcp_yaml();
    let mut app = w.app();
    // Over the 4 MiB line cap, so only the blob path can carry it.
    let big = "x".repeat(5 << 20);
    app.gateway = Arc::new(crate::worker::testing::FakeGateway::new(json!({"a": big})));
    let mut ctx = w.started(&app).await;
    app.agents.get_mut("lead").unwrap().prefetch = Some("snap".into());
    let out = app.agent("W-1", &mut ctx, "lead", json!({"script_lines": 1})).await.unwrap();
    let job = out["_job"].as_str().unwrap();
    let on_worker: Value = serde_json::from_str(&std::fs::read_to_string(
        w.worker.path().join("data/jobs").join(job).join("input.json")).unwrap()).unwrap();
    assert_eq!(on_worker["mcp_prefetch"]["a"].as_str().map(str::len), Some(5 << 20));
    assert_eq!(std::fs::read_dir(w.worker.path().join("data/worker/blobs")).map_or(0, |d| d.count()), 0, "taken");
}

#[tokio::test]
async fn mcp_prepare_gives_tools_only_to_roles_with_live_calls() {
    let w = WorkerRun::new().await;
    w.mcp_yaml();
    let mut app = w.app();
    app.gateway = Arc::new(crate::worker::testing::FakeGateway::new(json!({"a": 1})));
    let mut a = crate::worker::testing::agent();
    a.model = "gpt-6.1-codex".into(); // prefetch needs no Claude model (spec §6.1)
    a.prefetch = Some("snap".into());
    let mut input = json!({});
    assert!(app.mcp_prepare(&a, "j1", &mut input).await.unwrap().is_none());
    assert_eq!(input["mcp_prefetch"], json!({"a": 1}));
    a.mcp = vec![("loki".into(), "q".into())];
    let (cfg, tools) = app.mcp_prepare(&a, "j2", &mut json!({})).await.unwrap().unwrap();
    assert_eq!(tools["loki"], ["q"]);
    assert!(cfg.servers.contains_key("loki"), "the config it loaded comes back with the tools");
}
```

Change `an_mcp_role_is_refused_on_a_worker` to expect the new text: `"role lead calls MCP servers live, which run on this machine only; this run is on worker w"`. Give it `w.mcp_yaml()` and a `FakeGateway`, and keep `prefetch = None`.

- [ ] **Step 2: run them.** `cargo test -p dat prefetch mcp_prepare_gives mcp_role_is_refused` fails to compile: there is no `App.gateway` and no `FakeGateway`.

- [ ] **Step 3: the seam.** In `mcp.rs`:

```rust
/// The gateway as flow uses it at job start. Tests swap in a fake (`worker::testing::FakeGateway`).
pub trait Gateway: Send + Sync {
    /// Starts or updates the gateway with `cfg`, then the health of `need` (`needed_health`).
    fn ready<'a>(&'a self, root: &'a Path, cfg: &'a GatewayConfig, need: &'a [&'a String])
        -> crate::executor::BoxFut<'a, BTreeMap<String, String>>;
    fn prefetch<'a>(&'a self, root: &'a Path, cfg: &'a GatewayConfig, set: &'a str, job: &'a str, role: &'a str)
        -> crate::executor::BoxFut<'a, serde_json::Value>;
}

/// The `dat-mcp` container on this machine.
pub struct Docker;

impl Gateway for Docker {
    fn ready<'a>(&'a self, root: &'a Path, cfg: &'a GatewayConfig, need: &'a [&'a String])
        -> crate::executor::BoxFut<'a, BTreeMap<String, String>> {
        Box::pin(async move {
            ensure_gateway(root, cfg).await?;
            needed_health(root, need).await
        })
    }

    fn prefetch<'a>(&'a self, root: &'a Path, cfg: &'a GatewayConfig, set: &'a str, job: &'a str, role: &'a str)
        -> crate::executor::BoxFut<'a, serde_json::Value> {
        Box::pin(prefetch(root, cfg, set, job, role))
    }
}
```

Add `pub gateway: Arc<dyn crate::mcp::Gateway>` to `App`, with the doc `/// The MCP gateway (\`mcp::Docker\`); tests swap in a fake.` Every `App { … }` literal gets `gateway: Arc::new(crate::mcp::Docker)`: `main.rs` `serve`, `test_app`, and the four test literals in `flow.rs` (search `cleanup_turns: Default::default()`).

In `worker/testing.rs`:

```rust
/// `mcp::Gateway` without Docker: every server healthy, one fixed prefetch result.
pub(crate) struct FakeGateway {
    prefetch: Value,
    seen: Mutex<Vec<(String, String, String)>>,
}

impl FakeGateway {
    pub fn new(prefetch: Value) -> FakeGateway {
        FakeGateway { prefetch, seen: Mutex::new(vec![]) }
    }

    pub fn prefetches(&self) -> Vec<(String, String, String)> {
        self.seen.lock().unwrap().clone()
    }
}

impl crate::mcp::Gateway for FakeGateway {
    fn ready<'a>(&'a self, _: &'a Path, _: &'a dat_core::mcp::GatewayConfig, need: &'a [&'a String])
        -> BoxFut<'a, std::collections::BTreeMap<String, String>> {
        Box::pin(async move { Ok(need.iter().map(|s| ((*s).clone(), "ok".to_string())).collect()) })
    }

    fn prefetch<'a>(&'a self, _: &'a Path, _: &'a dat_core::mcp::GatewayConfig, set: &'a str, job: &'a str, role: &'a str)
        -> BoxFut<'a, Value> {
        self.seen.lock().unwrap().push((set.into(), job.into(), role.into()));
        Box::pin(async move { Ok(self.prefetch.clone()) })
    }
}
```

In `ScriptedExecutor::agent_job`, first line of the async block: `crate::runner::job_dir(&self.0.root, &spec.id, &spec.input)?;`. That writes the input the worker got, as `LocalExecutor::run_agent` does.

- [ ] **Step 4: `mcp_prepare`.** Replace `ensure_gateway` + `needed_health` with `self.gateway.ready(&self.root, &cfg, &need).await?` and `crate::mcp::prefetch(…)` with `self.gateway.prefetch(&self.root, &cfg, set, job_id, &agent.role).await?`. The doc and return become:

```rust
/// Validates the role's MCP references, makes sure the gateway runs and every needed server is
/// healthy (one deduplicated Inbox item per server), and runs the prefetch into `input`. Returns
/// the config it loaded with the tools of the role's live calls: `None` for a role without `mcp:`
/// entries (prefetch only). Such a role gets no grant, no key and no MCP config, on any machine
/// (run host spec §6.1).
async fn mcp_prepare(&self, agent: &Agent, job_id: &str, input: &mut Value) -> Result<Option<(GatewayConfig, BTreeMap<String, Vec<String>>)>> {
    …unchanged up to the prefetch…
    Ok((!agent.mcp.is_empty()).then_some((cfg, tools)))
}
```

- [ ] **Step 5: the refusal.** In `agent_job`, replace the `uses_mcp` block:

```rust
// Prefetch runs here and travels in the input. Live calls need this machine's gateway.
if let (false, Some(w)) = (agent.mcp.is_empty(), exec.worker()) {
    bail!("role {role} calls MCP servers live, which run on this machine only; this run is on worker {w}");
}
```

The `JobSpec.mcp` match in `agent_job` keeps its shape, with the new payload: `Some((_, tools)) => Some(crate::mcp::grant_for(&self.root, &job_id, &agent, tools)?)`, `None => None`. Rename the binding `mcp_prepared`. A prefetch-only role now gets `None`, so it gets `mcp: None`. Import `dat_core::mcp::GatewayConfig` in `flow.rs` if it isn't yet.

- [ ] **Step 6: docs.** In `docs/MANUAL.md` §10, replace the "**Workers**" paragraph with:

> **Workers**: prefetch runs on this machine and its results travel in the job's input, so a role with only `prefetch:` runs on a LAN worker too. A role with `mcp:` (live calls) still runs on this machine only.

- [ ] **Step 7: run.** `cargo test -p dat prefetch mcp_prepare mcp_role` then `cargo test -p dat` and `cargo clippy --workspace`: all pass, no new warnings.
- [ ] **Step 8: commit** `feat(mcp): prefetch-only roles run on LAN workers`.

---

### Task 2: loopback e2e, a prefetch-only role on a worker (3a)

**Files:**
- Create: `scripts/worker-mcp-loopback-e2e.sh`

**Interfaces:**
- Consumes: Task 1; the structure of `scripts/worker-review-loopback-e2e.sh` (`sql`, `die`, `wait_for`, `pid_on`, `cleanup`, the `loop` worker block, the calc sandbox clone) and `scripts/mcp-e2e.sh` (Loki fixture, `MCP_LOKI_TOKEN`, `dat/mcp` build).
- Produces: `DAT_WORKER_MCP_E2E=1 scripts/worker-mcp-loopback-e2e.sh`. It prints `skipped …` without the variable. Run A (prefetch) is a function `run_prefetch`; Task 13 adds `run_live`.

- [ ] **Step 1: write the script.** Copy the preamble, helpers, trap and temp roots (`L=/tmp/dat-mcpw-laptop.*`, `W=/tmp/dat-mcpw-worker.*`) from `scripts/worker-review-loopback-e2e.sh`. Differences:
  - **Header comment:** what it checks, that it runs Haiku jobs, that it needs the Loki fixture, and that it takes over the machine's one `dat-mcp` gateway, so none may run.
  - **Preconditions**, each `die`ing with the fix:
    - `data/sandbox/calc` exists;
    - `grep -q '^MCP_LOKI_TOKEN=' "$APP/.env"` (fix: `echo MCP_LOKI_TOKEN=fixture-loki-token-0123456789 >> .env`, as `scripts/mcp-e2e.sh` adds);
    - a `CLAUDE_TOKEN_*` is in `$APP/.env`;
    - `docker ps -aq --filter name=^dat-mcp$` is empty. Fix: "another checkout's gateway runs: `docker rm -f dat-mcp`; its `dat serve` recreates it at its next MCP job".
  - **Setup:**
    - `scripts/loki-fixture.sh up`, then `seed` when the fixture was fresh (as in `mcp-e2e.sh`);
    - `docker build -q -f images/mcp/Dockerfile -t dat/mcp .`;
    - `cargo build -q -p dat -p dat-mcp`.
  - **Laptop root:**
    - the review script's links (`prompts schemas packages profiles`, `data/proxy` → `$APP/data/proxy`) and its 0600 `.env` copy of the `CLAUDE_TOKEN_*` lines, which here also copies the `MCP_LOKI_TOKEN` line;
    - `config/agents.yaml` copied, and the refiner made prefetch-only:

```bash
cp "$ROOT/config/agents.yaml" "$L/config/agents.yaml"
sed -i 's/^  refiner: *{ model: sonnet }$/  refiner: { model: sonnet, prefetch: log_snapshot }/' "$L/config/agents.yaml"
grep -q 'refiner: { model: sonnet, prefetch: log_snapshot }' "$L/config/agents.yaml" || die "config/agents.yaml has no one-line refiner to give a prefetch"
```

  - **Profile:** `echo e2e > "$L/config/active_profile"`. The `e2e` profile's `mcp.yaml` is the Loki fixture's (linked). Worker `loop`, as in the loopback scripts.
  - **Repository:** a clone of `data/sandbox/calc` at `$L/data/sandbox/calc`, which the `e2e` profile's `calc` repo (`source: data/sandbox/calc`) names.
  - **`run_prefetch`:**

```bash
run_prefetch() {
  KEY=MCPA-$(date +%s)
  cat > "$L/data/local/issues/$KEY.yaml" <<EOF
key: $KEY
summary: Look at the recent production errors
description: |
  Repository: calc. Read the error logs in your input (mcp_prefetch) and say in one line
  whether any of them mention calc. Ask no questions.
EOF
  "$DAT" --root "$L" start "$KEY" --on loop
  "$DAT" --root "$L" serve --model haiku > "$L/data/e2e-serve-a.log" 2>&1 &
  SERVE=$!
  refiner_job() { sql "SELECT job_id FROM events WHERE team_id = ? AND kind = 'job_started' AND json_extract(json, '$.role') = 'refiner' ORDER BY seq" "$KEY" | head -1; }
  refiner_done() { local j; j=$(refiner_job) && [ -n "$j" ] && [ -n "$(sql "SELECT 1 FROM events WHERE job_id = ? AND kind = 'job_finished'" "$j")" ]; }
  wait_for "the refiner's job of $KEY" 900 refiner_done
  JOB=$(refiner_job)
  [ "$(sql "SELECT json_extract(json, '$.machine') FROM events WHERE team_id = ? AND kind = 'placed'" "$KEY" | head -1)" = loop ] || die "$KEY was not placed on loop"
  python3 -I - "$W/data/jobs/$JOB/input.json" "$L/data/mcp/audit/$JOB.jsonl" <<'PY' || die "prefetch checks"
import json, sys
inp, audit = sys.argv[1:]
i = json.load(open(inp))
assert "mcp_prefetch" in i, "the worker's input.json has no mcp_prefetch"
lines = [json.loads(l) for l in open(audit) if l.strip()]
assert lines and all(l["via"] == "prefetch" for l in lines), f"audit: {lines}"
PY
  [ -z "$(ls "$L/data/mcp/grants" 2>/dev/null)" ] || die "a prefetch-only job left a grant"
  [ -z "$(docker ps -aq --filter "name=^dat-mcp-fwd-$(cat "$W/data/root-id")\$")" ] || die "3a must start no forwarder"
  "$DAT" --root "$L" stop "$KEY" >/dev/null
  kill "$SERVE"; wait "$SERVE" 2>/dev/null; SERVE=''
  echo "ok: $KEY's refiner ($JOB) ran on loop with its prefetch"
}
run_prefetch
echo "PASS: a prefetch-only role ran on the loopback worker"
```

  - **Cleanup**, added to the copied trap:
    - `docker rm -f dat-mcp` (the precondition made it this run's own) and any `dat-mcp-fwd-<id>` of `$W`'s root id;
    - the usual root-id leftovers;
    - the Loki fixture stays up for the next run.
  - On failure, logs go to `/tmp/dat-mcpw-loopback` (mode 700), as the review script does. `KEEP=1` keeps the roots.
- [ ] **Step 2: run it.** `DAT_WORKER_MCP_E2E=1 scripts/worker-mcp-loopback-e2e.sh`. Expected: `ok: …`, `PASS: …`, exit 0, and the cleanup line reports no leftovers. It costs one Haiku refiner job. Paste the PASS line into the commit body.
- [ ] **Step 3: commit** `test(e2e): a prefetch-only role on a loopback worker`.

---
### Task 3: protocol 3 and the MCP wire types

**Files:**
- Modify: `crates/core/src/mcp.rs`, `crates/dat/src/worker/proto.rs`, `crates/dat/src/executor.rs`, `crates/dat/src/runner.rs`, `crates/dat/src/mcp.rs` (`chat_grant`, `grant_for`), `crates/dat/src/flow.rs` (`JobSpec` literal), `crates/dat/src/worker/testing.rs` (`fake_job`, `shell_job`)

**Interfaces:**
- Produces:
  - In `dat_core::mcp`:
    - the wire types `FwdRequest { server: String, headers: Vec<(String, String)>, body: String /* base64 */ }` and `FwdReply { status: u16, headers: Vec<(String, String)>, body: String }`, both serde and `Debug` without headers or body;
    - the limits `FWD_SOCKET = "fwd.sock"`, `FWD_BODY_MAX = 16 << 20`, `FWD_LINE_MAX`;
    - the header filters `fwd_request_header(&str) -> bool` and `fwd_reply_header(&str) -> bool`;
    - the errors: `rpc_error(request: &[u8], code: i64, message: &str) -> Vec<u8>`, the codes `OUTCOME_UNKNOWN = -32001`, `NOT_MADE = -32002`, `REFUSED = -32003`, and the texts `OUTCOME_UNKNOWN_TEXT`, `NOT_MADE_TEXT`;
    - `bearer(headers: &[(String, String)]) -> Option<&str>`.
  - `proto::VERSION = 3`.
  - `proto::McpCall { req: String, op: String, server: String, headers: Vec<(String, String)>, body: String, blob: Option<BlobRef> }`
  - `proto::McpReply { req: String, status: u16, headers: Vec<(String, String)>, body: String, blob: Option<BlobRef> }`
  - `McpReply::rpc(req: &str, request: &[u8], code: i64, text: &str) -> McpReply` (HTTP 200, a JSON-RPC error body)
  - `Msg::McpCall(McpCall)` (`{"mcp_call": …}`, worker → laptop) and `Msg::McpReply(McpReply)` (`{"mcp_reply": …}`, laptop → worker)
  - `executor::WorkerMcp { key: String, servers: Vec<String>, endpoint: String }` (serde; `Debug` hides the key); `JobSpec.worker_mcp: Option<WorkerMcp>`
  - `runner::McpJob { key, servers, endpoint: Option<String>, grant: Option<String> }`, `McpJob::local(key, servers)`, `McpJob::base(&self) -> String`, `McpJob::host(&self) -> String`

- [ ] **Step 1: write the failing tests.** In `crates/core/src/mcp.rs` tests:

```rust
#[test]
fn forwarder_wire_and_errors() {
    assert!(fwd_request_header("Authorization") && fwd_request_header("mcp-protocol-version") && fwd_request_header("Mcp-Method"));
    assert!(fwd_request_header("content-type") && fwd_request_header("Accept"));
    assert!(!fwd_request_header("cookie") && !fwd_request_header("host") && !fwd_request_header("x-forwarded-for"));
    assert!(fwd_reply_header("Content-Type") && fwd_reply_header("mcp-session-id") && !fwd_reply_header("set-cookie"));
    let e: serde_json::Value = serde_json::from_slice(&rpc_error(br#"{"jsonrpc":"2.0","id":7,"method":"tools/call"}"#, OUTCOME_UNKNOWN, "x")).unwrap();
    assert_eq!(e, serde_json::json!({"jsonrpc": "2.0", "id": 7, "error": {"code": -32001, "message": "x"}}));
    let e: serde_json::Value = serde_json::from_slice(&rpc_error(b"not json", NOT_MADE, "y")).unwrap();
    assert_eq!(e["id"], serde_json::Value::Null);
    let h = vec![("authorization".to_string(), "Bearer k1".to_string())];
    assert_eq!(bearer(&h), Some("k1"));
    let r = FwdRequest { server: "loki".into(), headers: h, body: "c2VjcmV0".into() };
    let d = format!("{r:?}");
    assert!(!d.contains("k1") && !d.contains("c2VjcmV0"), "{d}");
    assert!(FWD_LINE_MAX > FWD_BODY_MAX / 3 * 4);
}
```

In `proto.rs` tests:

```rust
#[test]
fn mcp_messages_match_the_wire_format_and_hide_their_secrets() {
    let call = Msg::McpCall(McpCall { req: "r1".into(), op: "o1".into(), server: "loki".into(),
        headers: vec![("authorization".into(), "Bearer sekrit".into())], body: "e30=".into(), blob: None });
    let line = encode(&call);
    assert_eq!(line, r#"{"mcp_call":{"req":"r1","op":"o1","server":"loki","headers":[["authorization","Bearer sekrit"]],"body":"e30="}}"#);
    assert_eq!(decode(&line).unwrap(), call);
    let d = format!("{call:?}");
    assert!(!d.contains("sekrit") && !d.contains("e30="), "{d}");
    let reply = McpReply::rpc("r1", br#"{"id":3}"#, dat_core::mcp::REFUSED, "no");
    assert_eq!(reply.status, 200);
    let body: Value = serde_json::from_slice(&B64.decode(&reply.body).unwrap()).unwrap();
    assert_eq!((body["id"].clone(), body["error"]["code"].clone()), (json!(3), json!(-32003)));
    assert_eq!(decode(&encode(&Msg::McpReply(reply.clone()))).unwrap(), Msg::McpReply(reply));
    assert_eq!(VERSION, 3);
}
```

`blob_refs_check_their_fields` asserts `VERSION == 2`: delete that line. The new test pins 3.

In `executor.rs` tests:

```rust
#[test]
fn worker_mcp_travels_and_hides_its_key() {
    let m = WorkerMcp { key: "k-secret".into(), servers: vec!["loki".into()], endpoint: String::new() };
    assert!(!format!("{m:?}").contains("k-secret"));
    let mut spec = crate::worker::testing::fake_job(&["l"], 0);
    spec.worker_mcp = Some(m.clone());
    spec.mcp = Some(crate::runner::McpJob::local("never-sent".into(), vec!["loki".into()]));
    let v = serde_json::to_value(&spec).unwrap();
    assert_eq!(v["worker_mcp"]["key"], "k-secret");
    assert!(!v.to_string().contains("never-sent"), "JobSpec.mcp stays on this machine");
    let back: JobSpec = serde_json::from_value(v).unwrap();
    assert_eq!(back.worker_mcp, Some(m));
}
```

In `runner.rs`, beside `mcp_args_keep_key_out_of_argv`:

```rust
#[test]
fn mcp_args_use_the_worker_forwarder() {
    let (wt, jd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = crate::worker::testing::agent();
    let mcp = McpJob { key: "k".into(), servers: vec!["loki".into()], endpoint: Some("http://dat-mcp-fwd-ab12:8080".into()), grant: None };
    let token = ("T".to_string(), "v".to_string());
    let job = Job { id: "j", agent: &a, worktree: Some(wt.path()), job_dir: jd.path(), token: &token,
        model_override: None, proxy_key: "k1", refs: &[], box_socket: None, mcp: Some(&mcp) };
    let args = docker_args(&job, "1:1", "{}", "p");
    let s = args.join(" ");
    assert!(s.contains("NO_PROXY=dat-mcp-fwd-ab12") && s.contains("no_proxy=dat-mcp-fwd-ab12") && !s.contains("NO_PROXY=dat-mcp "), "{s}");
    let cfg = &args[args.iter().position(|x| x == "--mcp-config").unwrap() + 1];
    let v: serde_json::Value = serde_json::from_str(cfg).unwrap();
    assert_eq!(v["mcpServers"]["loki"]["url"], "http://dat-mcp-fwd-ab12:8080/loki");
}
```

Copy `docker_args`'s exact argument list from `mcp_args_keep_key_out_of_argv`, the test next to it, if it differs. Change that test's literal to `McpJob::local("secret-key-1".into(), vec!["loki".into()])`.

- [ ] **Step 2: run them.** `cargo test -p dat-core forwarder_wire` and `cargo test -p dat mcp_messages worker_mcp_travels mcp_args` fail to compile.

- [ ] **Step 3: `dat_core::mcp`.**

```rust
/// The worker forwarder's request to its daemon (run host spec §6.2): one JSON line on a fresh
/// connection to `data/worker/mcp/<FWD_SOCKET>`, answered by one `FwdReply` line.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct FwdRequest {
    pub server: String,
    /// Only those `fwd_request_header` keeps, the bearer among them.
    pub headers: Vec<(String, String)>,
    /// Base64.
    pub body: String,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct FwdReply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    /// Base64.
    pub body: String,
}

impl std::fmt::Debug for FwdRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FwdRequest").field("server", &self.server).finish_non_exhaustive()
    }
}

impl std::fmt::Debug for FwdReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FwdReply").field("status", &self.status).finish_non_exhaustive()
    }
}

pub const FWD_SOCKET: &str = "fwd.sock";
/// The largest MCP request or reply body of a worker job, either way.
pub const FWD_BODY_MAX: usize = 16 << 20;
/// The longest line on the forwarder socket: a full body in base64, plus headers.
pub const FWD_LINE_MAX: usize = FWD_BODY_MAX / 3 * 4 + (64 << 10);

/// Request headers that travel to the laptop's gateway: the bearer, content negotiation and MCP's own.
pub fn fwd_request_header(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    matches!(n.as_str(), "authorization" | "content-type" | "accept") || n.starts_with("mcp-")
}

/// Reply headers that travel back to the agent.
pub fn fwd_reply_header(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n == "content-type" || n.starts_with("mcp-")
}

/// The bearer key among `headers`.
pub fn bearer(headers: &[(String, String)]) -> Option<&str> {
    headers.iter().find(|(n, _)| n.eq_ignore_ascii_case("authorization"))?.1.strip_prefix("Bearer ")
}

/// The connection broke after the call left: it may have run. Never retried.
pub const OUTCOME_UNKNOWN: i64 = -32001;
/// The call never left this side.
pub const NOT_MADE: i64 = -32002;
/// The worker or the laptop refused the call (key, server, grant, limit).
pub const REFUSED: i64 = -32003;
pub const OUTCOME_UNKNOWN_TEXT: &str = "dat: the connection to the laptop broke after this MCP call was sent, so its outcome is unknown. \
    It was not retried. If it was a write, check its effect before calling again.";
pub const NOT_MADE_TEXT: &str = "dat: the laptop isn't reachable right now; this MCP call was not made.";

/// A JSON-RPC error answering `request` (its `id`, or null when it has none).
pub fn rpc_error(request: &[u8], code: i64, message: &str) -> Vec<u8> {
    let id = serde_json::from_slice::<serde_json::Value>(request).ok()
        .and_then(|v| v.get("id").cloned()).unwrap_or(serde_json::Value::Null);
    serde_json::json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}).to_string().into_bytes()
}
```

Add `use serde::{Deserialize, Serialize};` if `mcp.rs` lacks it.

- [ ] **Step 4: `proto.rs`.** Set `VERSION` to 3. Add to its doc: `3: MCP calls (\`mcp_call\`, \`mcp_reply\`), \`blob_get\` of a stored blob, \`mcp_probe\`.` Then:

```rust
/// Worker → laptop: an agent's MCP request (run host spec §6.2). A message, never an op event:
/// nothing stores it. `body` is base64. Over `BLOB_INLINE_MAX` it is a stored blob instead, read
/// with `blob_get {"blob": …}`.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct McpCall {
    pub req: String,
    pub op: String,
    pub server: String,
    pub headers: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob: Option<BlobRef>,
}

/// Laptop → worker: the answer to `McpCall` `req`. A body over `BLOB_INLINE_MAX` is uploaded
/// first (`blob_put` on the same connection) and named by `blob`.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct McpReply {
    pub req: String,
    pub status: u16,
    pub headers: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob: Option<BlobRef>,
}

impl McpReply {
    /// A JSON-RPC error for the agent, over HTTP 200.
    pub fn rpc(req: &str, request: &[u8], code: i64, text: &str) -> McpReply {
        McpReply { req: req.into(), status: 200, headers: vec![("content-type".into(), "application/json".into())],
            body: B64.encode(dat_core::mcp::rpc_error(request, code, text)), blob: None }
    }
}

impl std::fmt::Debug for McpCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpCall").field("req", &self.req).field("op", &self.op).field("server", &self.server).finish_non_exhaustive()
    }
}

impl std::fmt::Debug for McpReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpReply").field("req", &self.req).field("status", &self.status).finish_non_exhaustive()
    }
}
```

In `enum Msg`, after `Capacity`:

```rust
/// An agent's MCP request (`McpCall`); never stored.
McpCall(McpCall),
/// Its answer (`McpReply`); never stored.
McpReply(McpReply),
```

`Conn::route` (laptop) and `Daemon::handle` (worker) keep ignoring these until Tasks 7 and 9.

- [ ] **Step 5: `executor.rs`.**

```rust
/// A worker job's MCP access (run host spec §6.2): its key and the servers it may name. No grant
/// policy, tool list or upstream config: those stay on the laptop. `endpoint` is the worker's
/// forwarder. The worker's daemon sets it; whatever the laptop sends there is replaced.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerMcp {
    pub key: String,
    pub servers: Vec<String>,
    #[serde(default)]
    pub endpoint: String,
}

impl std::fmt::Debug for WorkerMcp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerMcp").field("servers", &self.servers).field("endpoint", &self.endpoint).finish_non_exhaustive()
    }
}
```

In `JobSpec`, after `shell`:

```rust
/// Worker runs with live MCP calls: what the worker needs of `mcp` (`RemoteExecutor::agent_job` fills it).
#[serde(default, skip_serializing_if = "Option::is_none")]
pub worker_mcp: Option<WorkerMcp>,
```

Change `mcp`'s doc to `/// This machine's view of the job's MCP access: key, servers and, for a worker job, the laptop's grant record. Never serialized: a worker gets \`worker_mcp\`.` Add `worker_mcp: None` to every `JobSpec { … }` literal: `flow.rs` `agent_job`, `testing::fake_job`, `testing::shell_job`, and any others the compiler names.

- [ ] **Step 6: `runner.rs`.**

```rust
/// MCP access for one job attempt (spec §5.2).
#[derive(Clone)]
pub struct McpJob {
    pub key: String,
    pub servers: Vec<String>,
    /// Where the job reaches MCP. `None` is this machine's gateway, `http://dat-mcp:8080`. A
    /// worker job's is its worker's forwarder (run host spec §6.2).
    pub endpoint: Option<String>,
    /// A worker job's grant record on the laptop (`mcp::worker_grant`); `None` on this machine.
    pub grant: Option<String>,
}

impl McpJob {
    pub fn local(key: String, servers: Vec<String>) -> McpJob {
        McpJob { key, servers, endpoint: None, grant: None }
    }

    pub fn base(&self) -> String {
        self.endpoint.clone().unwrap_or_else(|| "http://dat-mcp:8080".into())
    }

    /// The endpoint's host name, for `NO_PROXY`.
    pub fn host(&self) -> String {
        let b = self.base();
        let rest = b.split_once("://").map_or(b.as_str(), |(_, r)| r);
        rest.split([':', '/']).next().unwrap_or_default().to_string()
    }
}
```

In `docker_args`:

```rust
if let Some(m) = job.mcp {
    let host = m.host();
    args.extend(["-e".into(), "DAT_MCP_KEY".into(), "-e".into(), format!("NO_PROXY={host}"), "-e".into(), format!("no_proxy={host}")]);
}
```

and `"url": format!("{}/{s}", m.base())` in the `--mcp-config` block. In `run_with_docker`, `ContainerCleanup.grant` becomes `job.mcp.filter(|m| m.endpoint.is_none()).map(|m| mcp_grant_path(job.job_dir, &m.key))`: only this machine's grant files live there. In `mcp.rs`, `chat_grant` and `grant_for` return `McpJob::local(key, …)`.

- [ ] **Step 7: run.** Run `cargo test -p dat-core` and `cargo test -p dat` (the whole crate, since the version bump touches handshake tests), then `cargo clippy --workspace`. All pass.
- [ ] **Step 8: commit** `feat(worker): protocol 3 with MCP call messages; WorkerMcp and the forwarder endpoint`.

---

### Task 4: `dat-mcp forward` and `dat-mcp probe`

**Files:**
- Create: `crates/mcp-gateway/src/forward.rs`, `crates/mcp-gateway/tests/forward.rs`
- Modify: `crates/mcp-gateway/src/lib.rs` (`pub mod forward;`), `crates/mcp-gateway/src/main.rs`, `crates/mcp-gateway/Cargo.toml` (tokio features, if missing)

**Interfaces:**
- Consumes: Task 3's `dat_core::mcp` wire types.
- Produces:
  - `dat_mcp::forward::router(socket: PathBuf) -> axum::Router`
  - `dat_mcp::forward::run(socket: PathBuf, listen: SocketAddr) -> anyhow::Result<()>`
  - `dat_mcp::forward::probe(url: &str, key: &str) -> anyhow::Result<usize>`: `initialize`, then `tools/list`; returns the number of tools
  - CLI `dat-mcp forward --socket <path> [--listen <addr>]` (default `0.0.0.0:8080`)
  - CLI `dat-mcp probe <url>`, with `DAT_MCP_KEY` in the environment, never in argv. It prints `{"ok":true,"tools":N}` or `{"ok":false,"error":"…"}`, and exits 1 on failure.

- [ ] **Step 1: write the failing tests** (`crates/mcp-gateway/tests/forward.rs`):

```rust
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use dat_core::mcp::{FwdReply, FwdRequest};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// A fake worker daemon on `sock`: records each request; `answer` makes the reply (None: hang up).
fn fake_daemon(sock: &Path, answer: fn(&FwdRequest) -> Option<FwdReply>) -> Arc<Mutex<Vec<FwdRequest>>> {
    let seen = Arc::new(Mutex::new(vec![]));
    let l = tokio::net::UnixListener::bind(sock).unwrap();
    let s = seen.clone();
    tokio::spawn(async move {
        loop {
            let (stream, _) = l.accept().await.unwrap();
            let (r, mut w) = stream.into_split();
            let mut line = String::new();
            BufReader::new(r).read_line(&mut line).await.unwrap();
            let req: FwdRequest = serde_json::from_str(&line).unwrap();
            let reply = answer(&req);
            s.lock().unwrap().push(req);
            if let Some(rep) = reply {
                w.write_all(format!("{}\n", serde_json::to_string(&rep).unwrap()).as_bytes()).await.unwrap();
            }
        }
    });
    seen
}

async fn serve(sock: PathBuf) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, dat_mcp::forward::router(sock)).await.unwrap() });
    url
}

fn echo(req: &FwdRequest) -> Option<FwdReply> {
    let v: Value = serde_json::from_slice(&B64.decode(&req.body).unwrap()).unwrap();
    Some(FwdReply { status: 200, headers: vec![("content-type".into(), "application/json".into()), ("set-cookie".into(), "x".into())],
        body: B64.encode(json!({"jsonrpc": "2.0", "id": v["id"], "result": {"server": req.server}}).to_string()) })
}

#[tokio::test]
async fn a_post_goes_to_the_daemon_with_only_the_allowed_headers() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("fwd.sock");
    let seen = fake_daemon(&sock, echo);
    let url = serve(sock).await;
    let resp = reqwest::Client::new().post(format!("{url}/loki")).bearer_auth("k1")
        .header("Mcp-Protocol-Version", "2025-06-18").header("Cookie", "c").header("X-Other", "o")
        .json(&json!({"jsonrpc": "2.0", "id": 5, "method": "tools/list"})).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert!(resp.headers().get("set-cookie").is_none(), "reply headers are filtered too");
    let v: Value = resp.json().await.unwrap();
    assert_eq!(v["result"]["server"], "loki");
    let req = seen.lock().unwrap()[0].clone();
    let names: Vec<String> = req.headers.iter().map(|(n, _)| n.to_ascii_lowercase()).collect();
    assert!(names.contains(&"authorization".into()) && names.contains(&"mcp-protocol-version".into()));
    assert!(!names.iter().any(|n| n == "cookie" || n == "x-other" || n == "host"), "{names:?}");
}

#[tokio::test]
async fn the_forwarder_answers_what_it_can_itself() {
    let tmp = tempfile::tempdir().unwrap();
    let url = serve(tmp.path().join("none.sock")).await;
    let c = reqwest::Client::new();
    assert_eq!(c.get(format!("{url}/loki")).send().await.unwrap().status().as_u16(), 405, "no server→client stream");
    // No daemon: the call never left.
    let v: Value = c.post(format!("{url}/loki")).bearer_auth("k").json(&json!({"jsonrpc": "2.0", "id": 9, "method": "x"}))
        .send().await.unwrap().json().await.unwrap();
    assert_eq!((v["id"].clone(), v["error"]["code"].clone()), (json!(9), json!(dat_core::mcp::NOT_MADE)));
    // Over 16 MiB is refused before anything is sent.
    let big = vec![b'x'; dat_core::mcp::FWD_BODY_MAX + 1];
    assert_eq!(c.post(format!("{url}/loki")).body(big).send().await.unwrap().status().as_u16(), 413);
}

#[tokio::test]
async fn a_daemon_that_hangs_up_after_the_request_means_outcome_unknown() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("fwd.sock");
    let seen = fake_daemon(&sock, |_| None);
    let url = serve(sock).await;
    let v: Value = reqwest::Client::new().post(format!("{url}/loki")).bearer_auth("k")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call"})).send().await.unwrap().json().await.unwrap();
    assert_eq!(v["error"]["code"], json!(dat_core::mcp::OUTCOME_UNKNOWN));
    assert_eq!(seen.lock().unwrap().len(), 1, "sent once, never again");
}

#[tokio::test]
async fn probe_initializes_and_counts_the_tools() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("fwd.sock");
    fake_daemon(&sock, |req| {
        let v: Value = serde_json::from_slice(&B64.decode(&req.body).unwrap()).unwrap();
        let result = match v["method"].as_str() {
            Some("initialize") => json!({"protocolVersion": "2025-06-18", "capabilities": {}, "serverInfo": {"name": "f", "version": "0"}}),
            Some("tools/list") => json!({"tools": [{"name": "a", "inputSchema": {}}, {"name": "b", "inputSchema": {}}]}),
            _ => json!({}),
        };
        Some(FwdReply { status: 200, headers: vec![("content-type".into(), "application/json".into())],
            body: B64.encode(json!({"jsonrpc": "2.0", "id": v["id"], "result": result}).to_string()) })
    });
    let url = serve(sock).await;
    assert_eq!(dat_mcp::forward::probe(&format!("{url}/loki"), "k").await.unwrap(), 2);
}
```

- [ ] **Step 2: run them.** `cargo test -p dat-mcp --test forward` fails to compile: there is no `forward` module.

- [ ] **Step 3: `forward.rs`.**

```rust
//! `dat-mcp forward` (run host spec §6.2): on a LAN worker, the endpoint its agents call. Each
//! HTTP POST to `/<server>` goes, as one `FwdRequest` line, to the worker daemon's socket, and
//! its one `FwdReply` line comes back. No config, grants, OAuth or audit: it holds no policy,
//! and nothing is stored. GET (a server→client stream) is 405, as at the gateway.

use axum::extract::{Path as UrlPath, Request};
use axum::response::{IntoResponse, Response};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use dat_core::mcp::{self as m, FwdReply, FwdRequest};
use http::{Method, StatusCode};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

/// Above the daemon's own 95 s wait for the laptop: the daemon always answers first.
const ANSWER_WAIT: Duration = Duration::from_secs(120);

pub fn router(socket: PathBuf) -> axum::Router {
    let socket = Arc::new(socket);
    axum::Router::new().route("/{server}", axum::routing::any(move |UrlPath(server): UrlPath<String>, req: Request| {
        let socket = socket.clone();
        async move { forward(&socket, server, req).await }
    }))
}

pub async fn run(socket: PathBuf, listen: SocketAddr) -> anyhow::Result<()> {
    let l = tokio::net::TcpListener::bind(listen).await?;
    eprintln!("dat-mcp: forwarding :{} to {}", listen.port(), socket.display());
    axum::serve(l, router(socket)).await?;
    Ok(())
}

/// Whether the request had left this side when the exchange failed.
enum Failed {
    NotSent,
    Sent,
}

fn rpc(request: &[u8], code: i64, text: &str) -> Response {
    ([(http::header::CONTENT_TYPE, "application/json")], m::rpc_error(request, code, text)).into_response()
}

async fn forward(socket: &Path, server: String, req: Request) -> Response {
    if req.method() != Method::POST {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    if !m::valid_key(&server) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let headers: Vec<(String, String)> = req.headers().iter().filter(|(n, _)| m::fwd_request_header(n.as_str()))
        .filter_map(|(n, v)| Some((n.as_str().to_string(), v.to_str().ok()?.to_string()))).collect();
    let Ok(body) = axum::body::to_bytes(req.into_body(), m::FWD_BODY_MAX).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let line = serde_json::to_string(&FwdRequest { server, headers, body: B64.encode(&body) }).expect("serializes");
    match ask(socket, &line).await {
        Ok(r) => respond(r).unwrap_or_else(|| rpc(&body, m::OUTCOME_UNKNOWN, m::OUTCOME_UNKNOWN_TEXT)),
        Err(Failed::NotSent) => rpc(&body, m::NOT_MADE, "dat: the worker's daemon isn't answering; this MCP call was not made."),
        Err(Failed::Sent) => rpc(&body, m::OUTCOME_UNKNOWN, m::OUTCOME_UNKNOWN_TEXT),
    }
}

async fn ask(socket: &Path, line: &str) -> Result<FwdReply, Failed> {
    let s = tokio::time::timeout(Duration::from_secs(5), tokio::net::UnixStream::connect(socket)).await
        .map_err(|_| Failed::NotSent)?.map_err(|_| Failed::NotSent)?;
    let (r, mut w) = s.into_split();
    w.write_all(format!("{line}\n").as_bytes()).await.map_err(|_| Failed::NotSent)?;
    let mut buf = Vec::new();
    let mut r = BufReader::new(r).take(m::FWD_LINE_MAX as u64 + 1);
    match tokio::time::timeout(ANSWER_WAIT, r.read_until(b'\n', &mut buf)).await {
        Ok(Ok(n)) if n > 0 && n <= m::FWD_LINE_MAX && buf.ends_with(b"\n") => serde_json::from_slice(&buf).map_err(|_| Failed::Sent),
        _ => Err(Failed::Sent),
    }
}

fn respond(r: FwdReply) -> Option<Response> {
    let body = B64.decode(&r.body).ok()?;
    let mut resp = Response::builder().status(StatusCode::from_u16(r.status).ok()?);
    for (n, v) in r.headers.iter().filter(|(n, _)| m::fwd_reply_header(n)) {
        resp = resp.header(n.as_str(), v.as_str());
    }
    resp.body(axum::body::Body::from(body)).ok()
}

/// `initialize`, then `tools/list`, at `url` with bearer `key`: the number of tools offered.
pub async fn probe(url: &str, key: &str) -> anyhow::Result<usize> {
    let c = reqwest::Client::builder().timeout(Duration::from_secs(60)).build()?;
    let call = |id: u64, method: &str, params: serde_json::Value| {
        c.post(url).bearer_auth(key).header("Accept", "application/json, text/event-stream")
            .json(&serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).send()
    };
    let init = serde_json::json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "dat-probe", "version": "0"}});
    let v: serde_json::Value = call(1, "initialize", init).await?.error_for_status()?.json().await?;
    anyhow::ensure!(v.get("result").is_some(), "initialize: {}", v["error"]["message"].as_str().unwrap_or("no result"));
    let v: serde_json::Value = call(2, "tools/list", serde_json::json!({})).await?.error_for_status()?.json().await?;
    let tools = v["result"]["tools"].as_array()
        .ok_or_else(|| anyhow::anyhow!("tools/list: {}", v["error"]["message"].as_str().unwrap_or("no result")))?;
    Ok(tools.len())
}

/// `dat-mcp forward --socket <path> [--listen <addr>]`.
pub async fn main_forward(args: &[String]) -> anyhow::Result<()> {
    let opt = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let socket = opt("--socket").ok_or_else(|| anyhow::anyhow!("forward: --socket <path>"))?;
    let listen = opt("--listen").unwrap_or_else(|| "0.0.0.0:8080".into()).parse()?;
    run(socket.into(), listen).await
}

/// `dat-mcp probe <url>`, with the key in `DAT_MCP_KEY` (never in argv).
pub async fn main_probe(args: &[String]) -> anyhow::Result<()> {
    let url = args.first().ok_or_else(|| anyhow::anyhow!("probe: <url>"))?;
    let key = std::env::var("DAT_MCP_KEY").map_err(|_| anyhow::anyhow!("probe: DAT_MCP_KEY is not set"))?;
    match probe(url, &key).await {
        Ok(n) => println!("{}", serde_json::json!({"ok": true, "tools": n})),
        Err(e) => {
            println!("{}", serde_json::json!({"ok": false, "error": format!("{e:#}")}));
            std::process::exit(1);
        }
    }
    Ok(())
}
```

`dat-mcp` needs tokio's `net`, `io-util` and `time`. Its line is `features = ["sync", "signal"]` on top of the workspace's own. Add whichever of the three is missing.

- [ ] **Step 4: `main.rs`.** After the `umask` line, before `State::load`:

```rust
// Worker modes hold no policy: no config, grants, OAuth or audit is loaded (run host spec §6.2).
let args: Vec<String> = std::env::args().collect();
match args.get(1).map(String::as_str) {
    Some("forward") => return dat_mcp::forward::main_forward(&args[2..]).await,
    Some("probe") => return dat_mcp::forward::main_probe(&args[2..]).await,
    _ => {}
}
```

- [ ] **Step 5: run.** `cargo test -p dat-mcp` (all, `gateway.rs` included) and `cargo clippy -p dat-mcp`.
- [ ] **Step 6: commit** `feat(mcp): dat-mcp forward and probe modes for LAN workers`.

---

### Task 5: the gateway's agent listener on 127.0.0.1:8782

**Files:**
- Modify: `crates/dat/src/mcp.rs` (`gateway_args`, `ensure_gateway`)

**Interfaces:**
- Produces: `mcp::AGENT_PORT: u16 = 8782`, `mcp::agent_endpoint() -> String` (`http://127.0.0.1:8782`), `mcp::LAYOUT: &str = "2"`, `fn parse_inspect(&str) -> (String, String, bool)`, `fn outdated(have_image: &str, have_layout: &str, image: &str) -> bool`.

- [ ] **Step 1: write the failing tests.** Extend `gateway_args_are_hardened`'s `want` list with `"-p 127.0.0.1:8782:8080"` and `"--label dat.mcp.layout=2"`, and add `assert!(!a.contains("0.0.0.0:"), "loopback only");`. New test:

```rust
#[test]
fn an_older_gateway_layout_is_outdated() {
    assert_eq!(parse_inspect("sha256:a|2|true\n"), ("sha256:a".into(), "2".into(), true));
    assert_eq!(parse_inspect("sha256:a||false"), ("sha256:a".into(), String::new(), false));
    assert_eq!(parse_inspect(""), (String::new(), String::new(), false));
    assert!(!outdated("", "", "sha256:a"), "no gateway yet: nothing to replace");
    assert!(!outdated("sha256:a", "2", "sha256:a"));
    assert!(outdated("sha256:a", "", "sha256:a"), "a gateway without the 8782 port");
    assert!(outdated("sha256:old", "2", "sha256:a"));
}
```

- [ ] **Step 2: run.** `cargo test -p dat gateway_args an_older_gateway` fails.
- [ ] **Step 3: implement.**

```rust
/// The gateway's agent listener as this machine reaches it: worker jobs' calls only (run host
/// spec §6.2). Loopback only. 8781 (host control) never carries worker traffic.
pub const AGENT_PORT: u16 = 8782;

pub fn agent_endpoint() -> String {
    format!("http://127.0.0.1:{AGENT_PORT}")
}

/// The gateway container's layout. Another one (an older dat's) is recreated like a new image.
/// 2: the agent listener is published on 127.0.0.1:8782.
pub const LAYOUT: &str = "2";

/// `docker inspect -f '<image label>|<layout label>|<running>'` of the gateway.
fn parse_inspect(s: &str) -> (String, String, bool) {
    let mut f = s.trim().splitn(3, '|');
    let (image, layout, running) = (f.next().unwrap_or_default(), f.next().unwrap_or_default(), f.next().unwrap_or_default());
    (image.into(), layout.into(), running == "true")
}

/// A gateway that exists but runs another image or layout.
fn outdated(have_image: &str, have_layout: &str, image: &str) -> bool {
    !have_image.is_empty() && (have_image != image || have_layout != LAYOUT)
}
```

`gateway_args`: build the fixed part as a `Vec<String>` (a `format!` value can't sit in the `[&str; N]` array). Add `--label dat.mcp.layout={LAYOUT}` after the image label, and `-p 127.0.0.1:{AGENT_PORT}:8080` after `-p 127.0.0.1:8781:8781`. In `ensure_gateway`:

```rust
let inspect = String::from_utf8(docker(&["inspect", "-f",
    "{{index .Config.Labels \"dat.mcp.image\"}}|{{index .Config.Labels \"dat.mcp.layout\"}}|{{.State.Running}}", GATEWAY])?.stdout)?;
let (have, layout, running) = parse_inspect(&inspect);
if outdated(&have, &layout, &image) {
    // …the existing unexpired-grants / restart_pending / `rm -f` branch, unchanged…
}
```

The later `else if running != "true"` becomes `else if !running`. While grants are live, an outdated gateway is kept (`restart_pending`), as for a new image. Until it is recreated, worker calls get "not made" from the laptop's relay (Task 9). Task 13 documents this.

- [ ] **Step 4: run.** `cargo test -p dat mcp::` and `cargo clippy --workspace`.
- [ ] **Step 5: commit** `feat(mcp): publish the gateway's agent listener on 127.0.0.1:8782 for worker jobs`.

---

### Task 6: the laptop's worker grant records

**Files:**
- Modify: `crates/dat/src/mcp.rs`

**Interfaces:**
- Consumes: Task 3's `McpJob { endpoint, grant }`.
- Produces:
  - `mcp::WorkerGrant { key, job, role, tools: BTreeMap<String, Vec<String>>, max_calls: u32, timeout_secs: u64, deadlines: BTreeMap<String, u64>, op: Option<String>, expires: Option<u64>, created: u64 }` (serde; `Debug` leaves out `key`)
  - `mcp::worker_grant(root, cfg: &GatewayConfig, job_id, a: &Agent, tools) -> Result<runner::McpJob>`: writes the record only, no grant file; returns `McpJob { endpoint: None, grant: Some(id) }`
  - `mcp::valid_grant_id(&str) -> bool` (`g` + 16 lowercase hex)
  - `mcp::load_worker_grant(root, id) -> Result<WorkerGrant>`
  - `mcp::bind_worker_grant(root, id, op) -> Result<WorkerGrant>`: sets `op`. The same op again is fine; another is refused.
  - `mcp::activate_worker_grant(root, id, now: u64) -> Result<WorkerGrant>`: the first time, sets `expires = now + timeout_secs + 300`. Every time, writes the grant file if it is missing and unexpired.
  - `mcp::revoke_worker_op(root, op) -> usize`: for every record bound to `op`, deletes the grant file, then the record
  - `sweep_expired_grants` also drops records with `expires <= now`, and never-started records over 7 days old

- [ ] **Step 1: write the failing tests** (in `mcp.rs` tests):

```rust
fn grant_agent() -> crate::config::Agent {
    let mut a = crate::config::test_agent("lead");
    a.timeout_secs = 600;
    a.mcp_max_calls = 7;
    a
}

#[test]
fn a_worker_grant_is_recorded_first_and_lives_only_from_the_jobs_start() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let tools: BTreeMap<String, Vec<String>> = [("loki".to_string(), vec!["q".to_string()])].into();
    let m = worker_grant(d.path(), &cfg(), "K-1-lead-ab", &grant_agent(), &tools).unwrap();
    let id = m.grant.clone().unwrap();
    assert!(valid_grant_id(&id) && m.endpoint.is_none() && m.servers == ["loki"]);
    let rec = d.path().join(format!("data/mcp/worker/{id}.json"));
    assert_eq!(std::fs::metadata(&rec).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(!grant_path(d.path(), &m.key).exists(), "no live grant while the job is queued");
    let timeout = cfg().servers["loki"].timeout_secs;
    let g = load_worker_grant(d.path(), &id).unwrap();
    assert_eq!((g.expires, g.max_calls, g.deadlines["loki"]), (None, 7, timeout + 30));
    bind_worker_grant(d.path(), &id, "op1").unwrap();
    bind_worker_grant(d.path(), &id, "op1").unwrap();
    assert!(bind_worker_grant(d.path(), &id, "op2").is_err(), "a grant serves one op");
    let started = 1_000_000;
    let g = activate_worker_grant(d.path(), &id, started).unwrap();
    assert_eq!(g.expires, Some(started + 600 + 300), "expiry runs from the start, not the creation");
    let file: dat_core::mcp::Grant = serde_json::from_slice(&std::fs::read(grant_path(d.path(), &m.key)).unwrap()).unwrap();
    assert_eq!((file.job.as_str(), file.max_calls, file.expires), ("K-1-lead-ab", 7, started + 900));
    // Again (a restart, a second call): the same expiry, and a lost grant file comes back.
    std::fs::remove_file(grant_path(d.path(), &m.key)).unwrap();
    assert_eq!(activate_worker_grant(d.path(), &id, started + 50).unwrap().expires, Some(started + 900));
    assert!(grant_path(d.path(), &m.key).exists());
    assert_eq!(revoke_worker_op(d.path(), "op1"), 1);
    assert!(!grant_path(d.path(), &m.key).exists() && !rec.exists());
    assert_eq!(revoke_worker_op(d.path(), "op1"), 0);
}

#[test]
fn worker_grant_records_are_swept() {
    let d = tempfile::tempdir().unwrap();
    let tools: BTreeMap<String, Vec<String>> = [("loki".to_string(), vec!["q".to_string()])].into();
    let live = worker_grant(d.path(), &cfg(), "j1", &grant_agent(), &tools).unwrap().grant.unwrap();
    let ended = worker_grant(d.path(), &cfg(), "j2", &grant_agent(), &tools).unwrap().grant.unwrap();
    let queued = worker_grant(d.path(), &cfg(), "j3", &grant_agent(), &tools).unwrap().grant.unwrap();
    let now = crate::db::now() as u64;
    activate_worker_grant(d.path(), &live, now).unwrap();
    activate_worker_grant(d.path(), &ended, now - 2000).unwrap();
    sweep_expired_grants(d.path(), now).unwrap();
    assert!(load_worker_grant(d.path(), &live).is_ok() && load_worker_grant(d.path(), &queued).is_ok());
    assert!(load_worker_grant(d.path(), &ended).is_err());
    sweep_expired_grants(d.path(), now + 8 * 86400).unwrap();
    assert!(load_worker_grant(d.path(), &queued).is_err(), "a job that never started for 7 days");
    assert!(load_worker_grant(d.path(), "../x").is_err() && !valid_grant_id("g12"));
}
```

- [ ] **Step 2: run.** `cargo test -p dat worker_grant` fails to compile.
- [ ] **Step 3: implement.**

```rust
/// A worker job's grant, as this laptop keeps it (run host spec §6.2), in
/// `data/mcp/worker/<id>.json` (0600). The run's record names only `id`. The key goes neither
/// there nor to the worker's disk. The grant file the gateway reads exists only from the job's
/// start (`activate_worker_grant`) until `revoke_worker_op`.
#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct WorkerGrant {
    pub key: String,
    pub job: String,
    pub role: String,
    pub tools: BTreeMap<String, Vec<String>>,
    pub max_calls: u32,
    /// The job's limit; the grant lasts this plus 300 s from the job's start.
    pub timeout_secs: u64,
    /// Per server: its `timeout_secs` + 30 s, how long the laptop waits for the gateway.
    pub deadlines: BTreeMap<String, u64>,
    /// The agent op it went with, bound before Start.
    #[serde(default)]
    pub op: Option<String>,
    /// When the grant file expires; `None` until the worker reports the job started.
    #[serde(default)]
    pub expires: Option<u64>,
    pub created: u64,
}

/// `key` is a credential: `Debug` leaves it out.
impl std::fmt::Debug for WorkerGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerGrant").field("job", &self.job).field("role", &self.role).field("tools", &self.tools)
            .field("op", &self.op).field("expires", &self.expires).finish_non_exhaustive()
    }
}

/// The record of a job that never started is swept after this long.
const NEVER_STARTED: u64 = 7 * 86400;

pub fn valid_grant_id(id: &str) -> bool {
    id.len() == 17 && id.starts_with('g') && id[1..].bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn worker_grant_path(root: &Path, id: &str) -> Result<std::path::PathBuf> {
    if !valid_grant_id(id) { bail!("bad worker grant id"); }
    Ok(dir(root, "worker").join(format!("{id}.json")))
}

fn save_worker_grant(root: &Path, id: &str, g: &WorkerGrant) -> Result<()> {
    let p = worker_grant_path(root, id)?;
    mkdir_private(p.parent().unwrap())?;
    write_atomic(&p, &serde_json::to_vec(g)?)
}

pub fn load_worker_grant(root: &Path, id: &str) -> Result<WorkerGrant> {
    let p = worker_grant_path(root, id)?;
    Ok(serde_json::from_slice(&std::fs::read(&p).with_context(|| format!("worker grant {id}: gone (revoked or swept)"))?)?)
}

/// A worker job attempt's grant: a new key and record, and no grant file until the job starts.
pub fn worker_grant(root: &Path, cfg: &GatewayConfig, job_id: &str, a: &Agent, tools: &BTreeMap<String, Vec<String>>)
    -> Result<crate::runner::McpJob> {
    let key = crate::runner::random_key()?;
    let id = format!("g{}", &crate::runner::random_key()?[..16]);
    let deadlines = tools.keys().map(|s| (s.clone(), cfg.servers.get(s).map_or(59, |c| c.timeout_secs) + 30)).collect();
    save_worker_grant(root, &id, &WorkerGrant { key: key.clone(), job: job_id.into(), role: a.role.clone(), tools: tools.clone(),
        max_calls: a.mcp_max_calls, timeout_secs: a.timeout_secs, deadlines, op: None, expires: None, created: crate::db::now() as u64 })?;
    Ok(crate::runner::McpJob { key, servers: tools.keys().cloned().collect(), endpoint: None, grant: Some(id) })
}

pub fn bind_worker_grant(root: &Path, id: &str, op: &str) -> Result<WorkerGrant> {
    let mut g = load_worker_grant(root, id)?;
    match &g.op {
        Some(o) if o == op => {}
        Some(_) => bail!("worker grant {id} serves another op"),
        None => {
            g.op = Some(op.into());
            save_worker_grant(root, id, &g)?;
        }
    }
    Ok(g)
}

pub fn activate_worker_grant(root: &Path, id: &str, now: u64) -> Result<WorkerGrant> {
    let mut g = load_worker_grant(root, id)?;
    let expires = match g.expires {
        Some(e) => e,
        None => {
            let e = now + g.timeout_secs + 300;
            g.expires = Some(e);
            save_worker_grant(root, id, &g)?;
            e
        }
    };
    if expires > now && !grant_path(root, &g.key).exists() {
        write_grant(root, &g.key, &dat_core::mcp::Grant { job: g.job.clone(), role: g.role.clone(), tools: g.tools.clone(),
            max_calls: g.max_calls, expires })?;
    }
    Ok(g)
}

/// Ends every grant bound to `op`: the gateway refuses its key from now on.
pub fn revoke_worker_op(root: &Path, op: &str) -> usize {
    let mut n = 0;
    for e in std::fs::read_dir(dir(root, "worker")).into_iter().flatten().flatten() {
        let Some(g) = std::fs::read(e.path()).ok().and_then(|b| serde_json::from_slice::<WorkerGrant>(&b).ok()) else { continue };
        if g.op.as_deref() == Some(op) {
            let _ = std::fs::remove_file(grant_path(root, &g.key));
            let _ = std::fs::remove_file(e.path());
            n += 1;
        }
    }
    n
}
```

In `sweep_expired_grants`, after the grants loop:

```rust
for e in std::fs::read_dir(dir(root, "worker")).into_iter().flatten().flatten() {
    if e.path().extension().is_none_or(|x| x != "json") {
        continue; // in-flight .tmp writes
    }
    let g: Option<WorkerGrant> = std::fs::read(e.path()).ok().and_then(|b| serde_json::from_slice(&b).ok());
    let done = g.is_none_or(|g| match g.expires {
        Some(x) => x <= now,
        None => g.created + NEVER_STARTED <= now,
    });
    if done && std::fs::remove_file(e.path()).is_ok() {
        n += 1;
    }
}
```

- [ ] **Step 4: run.** `cargo test -p dat mcp::` and `cargo clippy --workspace`.
- [ ] **Step 5: commit** `feat(mcp): laptop records of worker jobs' grants, live only from the job's start`.

---

### Task 7: the worker daemon's MCP routes and forwarder socket

**Files:**
- Create: `crates/dat/src/worker/mcp_fwd.rs`
- Modify: `crates/dat/src/worker/mod.rs` (`pub mod mcp_fwd;`), `crates/dat/src/worker/daemon.rs` (`Daemon.mcp`, `serve`, `Handle::kill`, `handle`, `end_session`, `Session::for_test`), `crates/dat/src/worker/blobs.rs` (`store`), `crates/dat/src/worker/testing.rs` (`fwd_call`)

**Interfaces:**
- Consumes: Task 3 (`McpCall`, `McpReply`, `FwdRequest`, `FwdReply`, `rpc_error`, codes), Plan 2's `blobs`.
- Produces:
  - `mcp_fwd::IN_FLIGHT = 4`, `mcp_fwd::REPLY_DEADLINE` (95 s; 10 s in tests, so a 2-3 MiB blob round trip in a debug build never races it)
  - `mcp_fwd::dir(root) -> PathBuf` (`data/worker/mcp`), `mcp_fwd::socket_path(root) -> PathBuf`
  - `mcp_fwd::Routes` (`Default`):
    - `add(&self, key: &str, op: &str, job: &str, servers: &[String], owner: &Session) -> Result<RouteGuard<'_>>`
    - `rebind(&self, op: &str, s: &Session)` and `session_ended(&self, sid: u64)`
    - `reply(&self, sid: u64, r: McpReply) -> Option<BlobRef>`: hands back the blob of a reply that matches no waiting call (it came after the deadline, or from another session), for the caller to delete
    - `handle(&self, root: &Path, req: FwdRequest) -> FwdReply` (async) and `live(&self) -> bool`
  - `mcp_fwd::RouteGuard`: dropping it removes the route
  - `mcp_fwd::listen(daemon: Arc<Daemon>) -> Result<AbortHandle>`: serves the forwarder socket
  - `Daemon.mcp: mcp_fwd::Routes`
  - `blobs::store(root, r: &BlobRef, owner: &str, bytes: &[u8]) -> Result<()>`
  - `testing::fwd_call(sock: &Path, key: &str, server: &str, body: &Value) -> FwdReply` (async)
  - `daemon::Session::for_test(id: u64, client: &str, tx: mpsc::Sender<Msg>) -> Session` (`#[cfg(test)]`)

- [ ] **Step 1: write the failing tests.** In `mcp_fwd.rs`:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::daemon::Session;
    use dat_core::mcp::{FwdRequest, NOT_MADE, OUTCOME_UNKNOWN, REFUSED};
    use serde_json::{json, Value};

    fn req(key: &str, server: &str, id: u64) -> FwdRequest {
        FwdRequest { server: server.into(), headers: vec![("authorization".into(), format!("Bearer {key}"))],
            body: B64.encode(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call"}).to_string()) }
    }

    fn rpc_code(r: &FwdReply) -> Value {
        serde_json::from_slice::<Value>(&B64.decode(&r.body).unwrap()).unwrap()["error"]["code"].clone()
    }

    fn session(id: u64, client: &str) -> (Session, mpsc::Receiver<Msg>) {
        let (tx, rx) = mpsc::channel(16);
        (Session::for_test(id, client, tx), rx)
    }

    #[tokio::test]
    async fn a_call_goes_to_its_routes_laptop_and_back() {
        let tmp = tempfile::tempdir().unwrap();
        let routes = Arc::new(Routes::default());
        let (s, mut rx) = session(1, "laptop-a");
        let _g = routes.add("k1", "op1", "job1", &["loki".into()], &s).unwrap();
        assert!(routes.add("k1", "op2", "job2", &["loki".into()], &s).is_err(), "one route per key");
        let (r, root) = (routes.clone(), tmp.path().to_path_buf());
        let call = tokio::spawn(async move { r.handle(&root, req("k1", "loki", 4)).await });
        let Some(Msg::McpCall(c)) = rx.recv().await else { panic!("no call") };
        assert_eq!((c.op.as_str(), c.server.as_str()), ("op1", "loki"));
        assert_eq!(dat_core::mcp::bearer(&c.headers), Some("k1"));
        // Another session's answer is no answer.
        routes.reply(2, McpReply::rpc(&c.req, b"{}", REFUSED, "forged"));
        routes.reply(1, McpReply { req: c.req.clone(), status: 200, headers: vec![("content-type".into(), "application/json".into())],
            body: B64.encode(br#"{"jsonrpc":"2.0","id":4,"result":{}}"#), blob: None });
        let got = call.await.unwrap();
        assert_eq!(got.status, 200);
        assert_eq!(B64.decode(&got.body).unwrap(), br#"{"jsonrpc":"2.0","id":4,"result":{}}"#);
    }

    #[test]
    fn a_reply_that_matches_no_call_hands_back_its_blob() {
        let routes = Routes::default();
        let r = BlobRef::of("b1", b"late");
        let back = routes.reply(1, McpReply { req: "nobody".into(), status: 200, headers: vec![], body: String::new(), blob: Some(r) });
        assert_eq!(back.map(|b| b.id), Some("b1".to_string()));
    }

    #[tokio::test]
    async fn unknown_keys_other_servers_and_a_fifth_call_are_refused_here() {
        let tmp = tempfile::tempdir().unwrap();
        let routes = Arc::new(Routes::default());
        let (s, mut rx) = session(1, "a");
        let _g = routes.add("k1", "op1", "job1", &["loki".into()], &s).unwrap();
        assert_eq!(rpc_code(&routes.handle(tmp.path(), req("nope", "loki", 1)).await), json!(REFUSED));
        assert_eq!(rpc_code(&routes.handle(tmp.path(), req("k1", "other", 1)).await), json!(REFUSED));
        let mut calls = vec![];
        for i in 0..IN_FLIGHT {
            let (r, root) = (routes.clone(), tmp.path().to_path_buf());
            calls.push(tokio::spawn(async move { r.handle(&root, req("k1", "loki", i as u64)).await }));
        }
        for _ in 0..IN_FLIGHT {
            assert!(matches!(rx.recv().await, Some(Msg::McpCall(_))));
        }
        let fifth = routes.handle(tmp.path(), req("k1", "loki", 9)).await;
        assert_eq!(rpc_code(&fifth), json!(REFUSED));
        assert!(String::from_utf8(B64.decode(&fifth.body).unwrap()).unwrap().contains("at most 4"));
        assert!(rx.try_recv().is_err(), "the fifth never reached the laptop");
        drop(calls);
    }

    #[tokio::test]
    async fn a_lost_laptop_means_outcome_unknown_and_its_route_waits_for_its_own_laptop() {
        let tmp = tempfile::tempdir().unwrap();
        let routes = Arc::new(Routes::default());
        let (a, mut rx) = session(1, "a");
        let _g = routes.add("k1", "op1", "job1", &["loki".into()], &a).unwrap();
        let (r, root) = (routes.clone(), tmp.path().to_path_buf());
        let call = tokio::spawn(async move { r.handle(&root, req("k1", "loki", 1)).await });
        assert!(matches!(rx.recv().await, Some(Msg::McpCall(_))));
        routes.session_ended(1);
        assert_eq!(rpc_code(&call.await.unwrap()), json!(OUTCOME_UNKNOWN), "sent, then lost: never resent");
        assert_eq!(rpc_code(&routes.handle(tmp.path(), req("k1", "loki", 2)).await), json!(NOT_MADE), "fails at once, no wait");
        let (b, mut rx_b) = session(2, "b");
        routes.rebind("op1", &b);
        assert_eq!(rpc_code(&routes.handle(tmp.path(), req("k1", "loki", 3)).await), json!(NOT_MADE), "another laptop's follow takes nothing");
        assert!(rx_b.try_recv().is_err());
        let (a2, mut rx_a2) = session(3, "a");
        routes.rebind("op1", &a2);
        let (r, root) = (routes.clone(), tmp.path().to_path_buf());
        tokio::spawn(async move { r.handle(&root, req("k1", "loki", 4)).await });
        assert!(matches!(rx_a2.recv().await, Some(Msg::McpCall(_))), "its own laptop again, on its new connection");
    }

    #[tokio::test]
    async fn a_route_goes_with_its_guard_and_a_silent_laptop_times_out() {
        let tmp = tempfile::tempdir().unwrap();
        let routes = Routes::default();
        let (a, _rx) = session(1, "a");
        let g = routes.add("k1", "op1", "job1", &["loki".into()], &a).unwrap();
        assert!(routes.live());
        let started = std::time::Instant::now();
        assert_eq!(rpc_code(&routes.handle(tmp.path(), req("k1", "loki", 1)).await), json!(OUTCOME_UNKNOWN));
        assert!(started.elapsed() >= REPLY_DEADLINE);
        drop(g);
        assert!(!routes.live());
        assert_eq!(rpc_code(&routes.handle(tmp.path(), req("k1", "loki", 1)).await), json!(REFUSED));
    }

    #[tokio::test]
    async fn a_body_over_one_mib_goes_as_a_blob_its_laptop_may_take() {
        let tmp = tempfile::tempdir().unwrap();
        let routes = Arc::new(Routes::default());
        let (a, mut rx) = session(1, "laptop-a");
        let _g = routes.add("k1", "op1", "job1", &["loki".into()], &a).unwrap();
        let mut big = req("k1", "loki", 1);
        big.body = B64.encode(json!({"jsonrpc": "2.0", "id": 1, "params": {"pad": "x".repeat(3 << 20)}}).to_string());
        let (r, root) = (routes.clone(), tmp.path().to_path_buf());
        tokio::spawn(async move { r.handle(&root, big).await });
        let Some(Msg::McpCall(c)) = rx.recv().await else { panic!() };
        let blob = c.blob.clone().expect("a blob");
        assert!(c.body.is_empty());
        assert!(crate::worker::blobs::take(tmp.path(), &blob, "laptop-b").is_err(), "not another laptop's");
        assert!(crate::worker::blobs::take(tmp.path(), &blob, "laptop-a").unwrap().len() > 3 << 20);
    }
}
```

In `daemon.rs` tests:

```rust
#[tokio::test]
async fn the_forwarder_socket_refuses_an_unknown_key_without_a_laptop() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let sock = crate::worker::mcp_fwd::socket_path(tmp.path());
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777, 0o600);
    let r = crate::worker::testing::fwd_call(&sock, "nokey", "loki", &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).await;
    let v: Value = serde_json::from_slice(&B64.decode(&r.body).unwrap()).unwrap();
    assert_eq!((v["id"].clone(), v["error"]["code"].clone()), (json!(2), json!(dat_core::mcp::REFUSED)));
}
```

(`B64` in daemon tests: `use base64::{engine::general_purpose::STANDARD as B64, Engine};`.)

- [ ] **Step 2: run.** `cargo test -p dat mcp_fwd forwarder_socket` fails to compile.

- [ ] **Step 3: `blobs::store` and `testing::fwd_call`.**

```rust
/// A blob this worker makes for `owner` to fetch with `blob_get {"blob": …}` (an MCP request
/// body over 1 MiB). Taken once; unclaimed ones go with the hourly sweep.
pub fn store(root: &Path, r: &BlobRef, owner: &str, bytes: &[u8]) -> Result<()> {
    let mut inc = Incoming::create(root, r, owner)?;
    inc.write(bytes)?;
    inc.finish()
}
```

```rust
/// One forwarder request on `sock`, as `dat-mcp forward` makes it.
pub(crate) async fn fwd_call(sock: &Path, key: &str, server: &str, body: &Value) -> dat_core::mcp::FwdReply {
    use base64::{engine::general_purpose::STANDARD as B64, Engine};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let req = dat_core::mcp::FwdRequest { server: server.into(),
        headers: vec![("authorization".into(), format!("Bearer {key}")), ("content-type".into(), "application/json".into())],
        body: B64.encode(body.to_string()) };
    let (r, mut w) = tokio::net::UnixStream::connect(sock).await.unwrap().into_split();
    w.write_all(format!("{}\n", serde_json::to_string(&req).unwrap()).as_bytes()).await.unwrap();
    let mut line = String::new();
    tokio::io::BufReader::new(r).read_line(&mut line).await.unwrap();
    serde_json::from_str(&line).unwrap()
}
```

- [ ] **Step 4: `mcp_fwd.rs`.**

```rust
//! A LAN worker's side of live MCP calls (run host spec §6.2). An agent posts to the forwarder
//! container, which hands each request, as one line, to this daemon over `data/worker/mcp/fwd.sock`.
//! The daemon resolves the bearer key to exactly one route and sends `McpCall` on that route's
//! laptop connection only.
//!
//! - **A route** belongs to an agent op. It is added before the job's container starts and
//!   removed when the job ends.
//! - **Its connection** is the session that started the op, or the last one of the same laptop
//!   that followed it.
//! - **Without one**, calls fail at once ("not made"). A connection lost after the call left
//!   gives "outcome unknown". Nothing is resent. Nothing is kept beyond a large body's blob:
//!   a body over 1 MiB is stored as a blob in `data/worker/blobs`, taken once by the laptop, and
//!   an unmatched reply's blob is deleted at once. Any other leftover goes with the hourly sweep.

use super::daemon::{Daemon, Session};
use super::proto::{self, BlobRef, McpCall, McpReply, Msg};
use anyhow::{ensure, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use dat_core::mcp::{self as m, FwdReply, FwdRequest};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, Semaphore};
use tokio::task::AbortHandle;

/// Requests in flight per job (spec §6.2); the laptop holds the same limit per op.
pub const IN_FLIGHT: usize = 4;
/// The longest wait for the laptop's answer: above its own deadline (a server's
/// `timeout_secs` < 60, plus 30 s).
pub const REPLY_DEADLINE: Duration = Duration::from_secs(if cfg!(test) { 10 } else { 95 });
/// A forwarder connection must send its request within this long.
const REQUEST_WAIT: Duration = Duration::from_secs(10);

pub fn dir(root: &Path) -> PathBuf {
    root.join("data/worker/mcp")
}

pub fn socket_path(root: &Path) -> PathBuf {
    dir(root).join(m::FWD_SOCKET)
}

struct Route {
    op: String,
    client: String,
    servers: Vec<String>,
    /// (session id, its queue): `None` while its laptop is away.
    session: Mutex<Option<(u64, mpsc::Sender<Msg>)>>,
    slots: Arc<Semaphore>,
}

struct Pending {
    session: u64,
    tx: oneshot::Sender<McpReply>,
}

#[derive(Default)]
pub struct Routes {
    by_key: Mutex<HashMap<String, Arc<Route>>>,
    /// Request id → the waiting call. A session's end drops its entries: their calls hear at once.
    pending: Mutex<HashMap<String, Pending>>,
    /// Held while the forwarder container is ensured (Task 8).
    pub(crate) forwarder: tokio::sync::Mutex<()>,
}

/// Removes its route when the job ends, however it ends.
pub struct RouteGuard<'a> {
    routes: &'a Routes,
    key: String,
}

impl Drop for RouteGuard<'_> {
    fn drop(&mut self) {
        self.routes.by_key.lock().unwrap().remove(&self.key);
    }
}

fn reply(request: &[u8], code: i64, text: &str) -> FwdReply {
    FwdReply { status: 200, headers: vec![("content-type".into(), "application/json".into())], body: B64.encode(m::rpc_error(request, code, text)) }
}

impl Routes {
    pub fn add<'a>(&'a self, key: &str, op: &str, job: &str, servers: &[String], owner: &Session) -> Result<RouteGuard<'a>> {
        let mut by_key = self.by_key.lock().unwrap();
        ensure!(!by_key.contains_key(key), "job {job}: its MCP key is routed already");
        by_key.insert(key.into(), Arc::new(Route { op: op.into(), client: owner.client.clone(), servers: servers.to_vec(),
            session: Mutex::new(Some((owner.id, owner.tx.clone()))), slots: Arc::new(Semaphore::new(IN_FLIGHT)) }));
        Ok(RouteGuard { routes: self, key: key.into() })
    }

    pub fn live(&self) -> bool {
        !self.by_key.lock().unwrap().is_empty()
    }

    /// `s` follows op `op`: its routes answer over `s` from now on, if `s` is their own laptop.
    pub fn rebind(&self, op: &str, s: &Session) {
        for r in self.by_key.lock().unwrap().values().filter(|r| r.op == op && r.client == s.client) {
            *r.session.lock().unwrap() = Some((s.id, s.tx.clone()));
        }
    }

    pub fn session_ended(&self, sid: u64) {
        for r in self.by_key.lock().unwrap().values() {
            let mut s = r.session.lock().unwrap();
            if s.as_ref().is_some_and(|(id, _)| *id == sid) {
                *s = None;
            }
        }
        self.pending.lock().unwrap().retain(|_, p| p.session != sid);
    }

    /// The laptop's answer to request `r.req`: taken only from the session it went to. An
    /// answer that matches no waiting call gives back its blob, if it names one.
    pub fn reply(&self, sid: u64, r: McpReply) -> Option<BlobRef> {
        let mut pending = self.pending.lock().unwrap();
        match pending.get(&r.req) {
            Some(p) if p.session == sid => {
                let p = pending.remove(&r.req).expect("just seen");
                let _ = p.tx.send(r);
                None
            }
            _ => {
                eprintln!("worker daemon: an MCP reply for request {} from session {sid} matches no call of it", r.req);
                r.blob
            }
        }
    }

    pub async fn handle(&self, root: &Path, req: FwdRequest) -> FwdReply {
        let Ok(body) = B64.decode(&req.body) else { return reply(b"", m::REFUSED, "dat: a malformed MCP request") };
        let refuse = |text: &str| reply(&body, m::REFUSED, text);
        let Some(key) = m::bearer(&req.headers) else { return refuse("dat: no MCP key") };
        let Some(route) = self.by_key.lock().unwrap().get(key).cloned() else {
            return refuse("dat: this MCP key is not valid on this worker (its job has ended)");
        };
        if !route.servers.contains(&req.server) {
            return refuse("dat: this job has no MCP server of that name");
        }
        let Ok(_slot) = route.slots.clone().try_acquire_owned() else {
            return refuse("dat: at most 4 MCP calls at once per job; wait for one to finish");
        };
        let Some((sid, tx)) = route.session.lock().unwrap().clone() else { return reply(&body, m::NOT_MADE, m::NOT_MADE_TEXT) };
        let Ok(id) = crate::runner::random_key() else { return reply(&body, m::NOT_MADE, m::NOT_MADE_TEXT) };
        let (text, blob) = if body.len() > proto::BLOB_INLINE_MAX {
            let r = BlobRef::of(&id, &body);
            let (root, owner, bytes) = (root.to_path_buf(), route.client.clone(), body.clone());
            match tokio::task::spawn_blocking(move || super::blobs::store(&root, &r, &owner, &bytes).map(|()| r)).await {
                Ok(Ok(r)) => (String::new(), Some(r)),
                _ => return reply(&body, m::NOT_MADE, "dat: the worker couldn't store this MCP request; it was not made"),
            }
        } else {
            (req.body.clone(), None)
        };
        let (rtx, rrx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id.clone(), Pending { session: sid, tx: rtx });
        let call = McpCall { req: id.clone(), op: route.op.clone(), server: req.server, headers: req.headers, body: text, blob };
        // A full queue that stays full: the call never left.
        if !matches!(tokio::time::timeout(Duration::from_secs(5), tx.send(Msg::McpCall(call))).await, Ok(Ok(()))) {
            self.pending.lock().unwrap().remove(&id);
            return reply(&body, m::NOT_MADE, m::NOT_MADE_TEXT);
        }
        let got = tokio::time::timeout(REPLY_DEADLINE, rrx).await;
        self.pending.lock().unwrap().remove(&id);
        let Ok(Ok(r)) = got else { return reply(&body, m::OUTCOME_UNKNOWN, m::OUTCOME_UNKNOWN_TEXT) };
        let answer = match &r.blob {
            None => Some(r.body.clone()),
            Some(b) => {
                let (root, b, owner) = (root.to_path_buf(), b.clone(), route.client.clone());
                tokio::task::spawn_blocking(move || super::blobs::take(&root, &b, &owner)).await.ok()
                    .and_then(Result::ok).filter(|x| x.len() <= m::FWD_BODY_MAX).map(|x| B64.encode(x))
            }
        };
        match answer {
            Some(body) => FwdReply { status: r.status, headers: r.headers.into_iter().filter(|(n, _)| m::fwd_reply_header(n)).collect(), body },
            None => reply(&body, m::OUTCOME_UNKNOWN, m::OUTCOME_UNKNOWN_TEXT),
        }
    }
}

/// Serves `data/worker/mcp/fwd.sock` (dir 0700, socket 0600): one request per connection,
/// each in its own task.
pub fn listen(daemon: Arc<Daemon>) -> Result<AbortHandle> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let d = dir(&daemon.root);
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&d)?;
    std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700))?;
    let sock = socket_path(&daemon.root);
    let _ = std::fs::remove_file(&sock);
    let l = tokio::net::UnixListener::bind(&sock)?;
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))?;
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = l.accept().await else {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            };
            let d = daemon.clone();
            tokio::spawn(async move { serve_one(&d, stream).await });
        }
    });
    Ok(task.abort_handle())
}

async fn serve_one(d: &Daemon, stream: tokio::net::UnixStream) {
    use tokio::io::AsyncWriteExt;
    let (r, mut w) = stream.into_split();
    let mut r = tokio::io::BufReader::new(r);
    let line = match tokio::time::timeout(REQUEST_WAIT, proto::read_line_capped(&mut r, m::FWD_LINE_MAX)).await {
        Ok(Ok(proto::Line::Text(l))) => l,
        _ => return,
    };
    let answer = match serde_json::from_str::<FwdRequest>(&line) {
        Ok(req) if m::valid_key(&req.server) && req.headers.len() <= 64 => d.mcp.handle(&d.root, req).await,
        _ => reply(b"", m::REFUSED, "dat: a malformed MCP request"),
    };
    let mut out = serde_json::to_string(&answer).expect("serializes");
    out.push('\n');
    let _ = w.write_all(out.as_bytes()).await;
}
```

The guard's lifetime ties it to `&Routes`, which lives in the `Arc<Daemon>` that `agent_job` holds for the whole job.

- [ ] **Step 5: the daemon.**
  - **`Session::for_test`.** `#[cfg(test)] impl Session { pub(crate) fn for_test(id: u64, client: &str, tx: mpsc::Sender<Msg>) -> Session { … } }`, with fresh semaphores (`MAX_FOLLOWS`, 1).
  - **The `Daemon` struct.** Add `pub(crate) mcp: super::mcp_fwd::Routes` and `mcp_listener: Mutex<Option<AbortHandle>>`, initialised to `Default::default()` and `Mutex::new(None)` in `serve`.
  - **`serve`.** After the `Arc<Daemon>` is made, `*daemon.mcp_listener.lock().unwrap() = Some(super::mcp_fwd::listen(daemon.clone())?);`.
  - **`Handle::kill`.** It aborts `mcp_listener` too.
  - **`handle`.** New arms:

```rust
Msg::McpReply(r) => {
    // A late reply's blob would sit until the hourly sweep: delete it now (owner = this laptop).
    if let Some(b) = self.mcp.reply(me.id, r) {
        let (root, client) = (self.root.clone(), me.client.clone());
        tokio::task::spawn_blocking(move || {
            let _ = super::blobs::take(&root, &b, &client);
        });
    }
}
```

  and at the start of the `Msg::Follow { id, from_seq }` arm: `self.mcp.rebind(&id, me);` (a laptop that reconnected follows its op again).
  - **`end_session(id)`.** It calls `self.mcp.session_ended(id)`.

- [ ] **Step 6: run.** `cargo test -p dat mcp_fwd forwarder_socket`, then `cargo test -p dat worker::` and `cargo clippy --workspace`.
- [ ] **Step 7: commit** `feat(worker): MCP routes and the forwarder socket in the worker daemon`.

---

### Task 8: MCP agent jobs on the worker; the forwarder container

**Files:**
- Modify: `crates/dat/src/worker/mcp_fwd.rs`, `crates/dat/src/worker/daemon.rs` (`run_op` `agent_job` arm, `Daemon::agent_job`, `redact_value`), `crates/dat/src/worker/testing.rs` (`FakeExecutor`, `mcp_calls`)

**Interfaces:**
- Consumes: Tasks 3 and 7.
- Produces:
  - `mcp_fwd::check_worker_mcp(&WorkerMcp) -> Result<()>`
  - `mcp_fwd::forwarder_name(root) -> Result<String>` (`dat-mcp-fwd-<root id>`)
  - `mcp_fwd::forwarder_args(root, name, uid_gid, image_id) -> Vec<String>`
  - `mcp_fwd::ensure_forwarder(docker: &str, root: &Path, live: bool) -> Result<String>`: returns the endpoint, `http://<name>:8080`
  - `Daemon::ensure_forwarder(&self) -> Result<String>` (async; without a host docker, as in tests, it only names the endpoint)
  - Worker op event `{"mcp": "started"}`, emitted once the job's route exists, right before its container starts
  - `testing::mcp_calls(sock: &Path, spec: &JobSpec) -> Vec<Value>` (async). It runs the calls in `spec.input["mcp_calls"]`: each `{server, body, after_ms?}`, `"mcp_parallel": true` for all at once. It returns each reply body as JSON.
  - `FakeExecutor` puts that list in its output as `mcp_replies`, using `input["mcp_socket"]`. With `input["echo_mcp_key"]`, its stream line and output carry the key.

- [ ] **Step 1: write the failing tests.** In `daemon.rs` tests:

```rust
fn mcp_job(sock: &Path, calls: Value) -> Value {
    let mut spec = crate::worker::testing::fake_job(&["one"], 0);
    // The laptop's endpoint is ignored: the daemon names its own forwarder.
    spec.worker_mcp = Some(crate::executor::WorkerMcp { key: "mcpkey0123456789abcdef".into(), servers: vec!["loki".into()], endpoint: "http://evil:1".into() });
    spec.input = json!({"mcp_calls": calls, "mcp_socket": sock});
    serde_json::to_value(&spec).unwrap()
}

/// Follows op `id` to its end on `c`, answering each `McpCall` with `answer` (None: no answer).
async fn follow_answering(c: &mut Client, id: &str, mut answer: impl FnMut(&McpCall) -> Option<McpReply>) -> (Vec<Value>, Vec<McpCall>, Result<Value, String>) {
    c.send(&Msg::Follow { id: id.into(), from_seq: 0 }).await;
    let (mut events, mut calls) = (vec![], vec![]);
    loop {
        match c.recv().await.expect("the daemon hung up") {
            Msg::McpCall(call) => {
                if let Some(r) = answer(&call) {
                    c.send(&Msg::McpReply(r)).await;
                }
                calls.push(call);
            }
            Msg::Event { id: e, data, .. } if e == id => events.push(data),
            Msg::Result { id: r, ok, err } if r == id => return (events, calls, match err { Some(e) => Err(e), None => Ok(ok.unwrap_or_default()) }),
            _ => {}
        }
    }
}

fn ok_reply(call: &McpCall) -> Option<McpReply> {
    let v: Value = serde_json::from_slice(&B64.decode(&call.body).unwrap()).unwrap();
    Some(McpReply { req: call.req.clone(), status: 200, headers: vec![("content-type".into(), "application/json".into())],
        body: B64.encode(json!({"jsonrpc": "2.0", "id": v["id"], "result": {"ok": true}}).to_string()), blob: None })
}

#[tokio::test]
async fn an_mcp_job_routes_its_calls_to_its_laptop_and_leaves_no_trace() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    let sock = crate::worker::mcp_fwd::socket_path(tmp.path());
    c.send(&start("m1", "agent_job", mcp_job(&sock, json!([{"server": "loki", "body": {"jsonrpc": "2.0", "id": 7, "method": "tools/list"}}])))).await;
    let (events, calls, res) = follow_answering(&mut c, "m1", ok_reply).await;
    assert_eq!(calls.len(), 1);
    assert_eq!((calls[0].op.as_str(), calls[0].server.as_str()), ("m1", "loki"));
    assert!(events.iter().any(|e| e == &json!({"mcp": "started"})));
    let out = res.unwrap();
    assert_eq!(out["output"]["mcp_replies"][0]["result"]["ok"], true);
    assert_eq!(out["output"]["mcp_endpoint"], json!(format!("http://{}:8080", crate::worker::mcp_fwd::forwarder_name(tmp.path()).unwrap())),
        "the daemon sets the endpoint, whatever the laptop sent");
    for f in crate::worker::testing::files_under(&tmp.path().join("data/worker/ops")) {
        let text = std::fs::read_to_string(&f).unwrap_or_default();
        assert!(!text.contains("mcpkey0123456789abcdef") && !text.contains("tools/list"), "{} holds MCP traffic", f.display());
    }
    let after = crate::worker::testing::fwd_call(&sock, "mcpkey0123456789abcdef", "loki", &json!({"id": 1})).await;
    assert!(String::from_utf8(B64.decode(&after.body).unwrap()).unwrap().contains("its job has ended"));
}

#[tokio::test]
async fn a_laptop_that_drops_mid_call_hears_outcome_unknown_and_nothing_is_resent() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let sock = crate::worker::mcp_fwd::socket_path(tmp.path());
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    c.send(&start("m2", "agent_job", mcp_job(&sock, json!([{"server": "loki", "body": {"jsonrpc": "2.0", "id": 3, "method": "tools/call"}}])))).await;
    c.send(&Msg::Follow { id: "m2".into(), from_seq: 0 }).await;
    loop {
        if let Some(Msg::McpCall(_)) = c.recv().await { break; }
    }
    drop(c); // lost with the call in flight
    let mut c2 = Client::hello(&socket_path(tmp.path())).await;
    let (_, calls, res) = follow_answering(&mut c2, "m2", ok_reply).await;
    assert!(calls.is_empty(), "never resent");
    let reply = &res.unwrap()["output"]["mcp_replies"][0];
    assert_eq!(reply["error"]["code"], json!(dat_core::mcp::OUTCOME_UNKNOWN));
    assert_eq!(reply["id"], 3);
}

#[tokio::test]
async fn the_mcp_key_is_blanked_in_everything_the_worker_sends_or_keeps() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    let mut args = mcp_job(&crate::worker::mcp_fwd::socket_path(tmp.path()), json!([]));
    args["input"]["echo_mcp_key"] = json!(true);
    c.send(&start("m3", "agent_job", args)).await;
    let (events, _, res) = follow_answering(&mut c, "m3", ok_reply).await;
    let seen = format!("{events:?}{res:?}");
    assert!(!seen.contains("mcpkey0123456789abcdef") && seen.contains("<redacted>"), "{seen}");
    for f in crate::worker::testing::files_under(&tmp.path().join("data")) {
        assert!(!std::fs::read_to_string(&f).unwrap_or_default().contains("mcpkey0123456789abcdef"), "{}", f.display());
    }
}

#[tokio::test]
async fn bad_worker_mcp_is_refused_before_the_job() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    for (i, (key, servers)) in [("bad key!", vec!["loki"]), ("k0123456789abcdef", vec![]), ("k0123456789abcdef", vec!["loki", "loki"]),
        ("k0123456789abcdef", vec!["no/slash"])].into_iter().enumerate() {
        let mut spec = crate::worker::testing::fake_job(&["one"], 0);
        spec.id = format!("bad-{i}");
        spec.worker_mcp = Some(crate::executor::WorkerMcp { key: key.into(), servers: servers.into_iter().map(String::from).collect(), endpoint: String::new() });
        let e = c.run(&format!("b{i}"), "agent_job", serde_json::to_value(&spec).unwrap()).await.unwrap_err();
        assert!(e.contains("worker_mcp"), "{e}");
    }
}
```

Add `use super::proto::{McpCall, McpReply};` and `use base64::{engine::general_purpose::STANDARD as B64, Engine};` to the test module.

In `mcp_fwd.rs` tests:

```rust
#[test]
fn the_forwarder_is_named_by_its_root_and_hardened() {
    let tmp = tempfile::tempdir().unwrap();
    let name = forwarder_name(tmp.path()).unwrap();
    assert!(name.starts_with("dat-mcp-fwd-") && name.len() == "dat-mcp-fwd-".len() + 32);
    let a = forwarder_args(tmp.path(), &name, "1000:1000", "sha256:abc").join(" ");
    let mount = format!("-v {}:/mcp:ro", dir(tmp.path()).display());
    for want in ["--read-only", "--cap-drop ALL", "--security-opt no-new-privileges", "--user 1000:1000", "--network dat-agents",
        &format!("--name {name}"), &format!("--network-alias {name}"), "--label dat.mcp.mode=forward", "--label dat.mcp.image=sha256:abc",
        &mount, "dat/mcp forward --socket /mcp/fwd.sock --listen 0.0.0.0:8080", "--label dat.root="] {
        assert!(a.contains(want), "{want} in {a}");
    }
    assert!(!a.contains(" -p ") && !a.contains("--network-alias dat-mcp ") && !a.contains("--name dat-mcp "),
        "no port, never the gateway's name: local dat and a worker share one Docker");
}

#[test]
fn a_new_image_replaces_the_forwarder_only_when_no_route_is_live() {
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = tmp.path().join("docker.log");
    crate::worker::testing::write_script(&bin.join("docker"), &format!(r#"#!/bin/sh
echo "$@" >> {log}
case "$1 $2" in
  "image inspect") echo sha256:new ;;
  "inspect -f") echo "sha256:old|true" ;;
esac
exit 0
"#, log = log.display()));
    let docker = bin.join("docker").display().to_string();
    let root = tmp.path().join("root");
    std::fs::create_dir_all(root.join("data")).unwrap();
    ensure_forwarder_with(&docker, &root, true).unwrap();
    assert!(!std::fs::read_to_string(&log).unwrap().contains("rm -f"), "a live job's calls keep their forwarder");
    ensure_forwarder_with(&docker, &root, false).unwrap();
    let l = std::fs::read_to_string(&log).unwrap();
    assert!(l.contains("rm -f dat-mcp-fwd-") && l.contains("run -d --name dat-mcp-fwd-"), "{l}");
}
```

`ensure_forwarder_with` is `ensure_forwarder` without `runner::ensure_network`, which the test can't run. `ensure_forwarder` calls `ensure_network` and then it. The fake `docker` answers `inspect -f …` with an old image, so `run` follows the `rm -f`.

- [ ] **Step 2: run.** `cargo test -p dat mcp_job an_mcp_job a_laptop_that_drops the_mcp_key bad_worker_mcp forwarder` fails.

- [ ] **Step 3: `testing.rs`.**

```rust
/// Runs the MCP calls a test job's input asks for (`mcp_calls`: `{server, body, after_ms?}`;
/// `mcp_parallel` for all at once) through the forwarder socket `sock` with the job's key, and
/// returns each reply body.
pub(crate) async fn mcp_calls(sock: &Path, spec: &JobSpec) -> Vec<Value> {
    use base64::{engine::general_purpose::STANDARD as B64, Engine};
    let Some(m) = spec.mcp.as_ref() else { return vec![] };
    let calls: Vec<Value> = spec.input["mcp_calls"].as_array().cloned().unwrap_or_default();
    let one = |c: Value| {
        let (sock, key) = (sock.to_path_buf(), m.key.clone());
        async move {
            if let Some(ms) = c["after_ms"].as_u64() {
                tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            }
            let r = fwd_call(&sock, &key, c["server"].as_str().unwrap_or("loki"), &c["body"]).await;
            serde_json::from_slice(&B64.decode(&r.body).unwrap_or_default()).unwrap_or(Value::Null)
        }
    };
    if spec.input["mcp_parallel"] == true {
        // All in flight together; results in input order.
        let handles: Vec<_> = calls.into_iter().map(|c| tokio::spawn(one(c))).collect();
        let mut out = vec![];
        for h in handles {
            out.push(h.await.unwrap_or(Value::Null));
        }
        out
    } else {
        let mut out = vec![];
        for c in calls {
            out.push(one(c).await);
        }
        out
    }
}
```

In `FakeExecutor::agent_job`, before it builds the output:

```rust
let replies = match spec.input["mcp_socket"].as_str() {
    Some(s) => mcp_calls(Path::new(s), &spec).await,
    None => vec![],
};
let key = spec.mcp.as_ref().map(|m| m.key.clone()).unwrap_or_default();
if spec.input["echo_mcp_key"] == true {
    let line = format!("my key is {key}");
    on_line(&line, &dat_core::stream::parse_line(&line));
}
```

The output object gets `"mcp_replies": replies`, `"mcp_endpoint": spec.mcp.as_ref().and_then(|m| m.endpoint.clone())`, and, with `echo_mcp_key`, `"key": key`. Find where `FakeExecutor` builds `Outcome.output` and add the fields there.

- [ ] **Step 4: `mcp_fwd.rs`: the container and the check.**

```rust
/// The laptop's `WorkerMcp`, made fit to use here: a real key and at most 32 distinct server
/// names. `endpoint` is ignored; the daemon sets it.
pub fn check_worker_mcp(m: &crate::executor::WorkerMcp) -> Result<()> {
    ensure!(m::valid_key(&m.key) && m.key.len() >= 16, "worker_mcp: bad key");
    ensure!(!m.servers.is_empty() && m.servers.len() <= 32, "worker_mcp: 1 to 32 servers");
    let mut seen = std::collections::BTreeSet::new();
    for s in &m.servers {
        ensure!(m::valid_key(s) && seen.insert(s), "worker_mcp: bad or repeated server name");
    }
    Ok(())
}

pub fn forwarder_name(root: &Path) -> Result<String> {
    Ok(format!("dat-mcp-fwd-{}", crate::runner::root_id(root)?))
}

pub fn forwarder_args(root: &Path, name: &str, uid_gid: &str, image_id: &str) -> Vec<String> {
    let mut a: Vec<String> = ["run", "-d", "--name", name, "--restart", "unless-stopped", "--read-only", "--cap-drop", "ALL",
        "--security-opt", "no-new-privileges", "--memory", "128m", "--cpus", "0.5", "--user", uid_gid,
        "--network", crate::runner::NETWORK, "--network-alias", name,
        "--label", "dat.mcp.mode=forward"].map(String::from).to_vec();
    a.extend(["--label".to_string(), format!("dat.mcp.image={image_id}")]);
    a.extend(crate::runner::root_labels(root));
    a.extend(["-v".to_string(), format!("{}:/mcp:ro", dir(root).display())]);
    a.extend(["dat/mcp", "forward", "--socket", "/mcp/fwd.sock", "--listen", "0.0.0.0:8080"].map(String::from));
    a
}

/// The worker's forwarder runs `dat/mcp` as built here; its endpoint. A forwarder of an older
/// image is replaced only while no route is `live`: replacing it would break those jobs' calls
/// (spec §6.2). Blocking: run it off the runtime.
pub fn ensure_forwarder(docker: &str, root: &Path, live: bool) -> Result<String> {
    crate::runner::ensure_network(root)?;
    ensure_forwarder_with(docker, root, live)
}

fn ensure_forwarder_with(docker: &str, root: &Path, live: bool) -> Result<String> {
    let run = |args: &[&str]| std::process::Command::new(docker).args(args).output();
    let name = forwarder_name(root)?;
    let image = String::from_utf8(run(&["image", "inspect", "-f", "{{.Id}}", "dat/mcp"])?.stdout)?.trim().to_string();
    ensure!(!image.is_empty(), "image dat/mcp missing on this worker: `dat worker setup` builds it");
    let seen = run(&["inspect", "-f", "{{index .Config.Labels \"dat.mcp.image\"}}|{{.State.Running}}", &name])?;
    let text = String::from_utf8_lossy(&seen.stdout).trim().to_string();
    let (have, running) = text.split_once('|').unwrap_or(("", "false"));
    let mut exists = seen.status.success();
    if exists && have != image && !live {
        run(&["rm", "-f", &name])?;
        exists = false;
    }
    if !exists {
        let uid_gid = format!("{}:{}", crate::runner::id("-u")?, crate::runner::id("-g")?);
        let out = std::process::Command::new(docker).args(forwarder_args(root, &name, &uid_gid, &image)).output()?;
        let err = String::from_utf8_lossy(&out.stderr);
        ensure!(out.status.success() || err.contains("is already in use"), "starting {name}: {err}");
    } else if running != "true" {
        ensure!(run(&["start", &name])?.status.success(), "starting {name}");
    }
    // A recreated dat-agents network drops it; `already exists` is the usual answer.
    let out = run(&["network", "connect", "--alias", &name, crate::runner::NETWORK, &name])?;
    let err = String::from_utf8_lossy(&out.stderr);
    ensure!(out.status.success() || err.contains("already exists"), "connecting {name} to {}: {err}", crate::runner::NETWORK);
    Ok(format!("http://{name}:8080"))
}
```

`runner::id` is `pub(crate)` or private. Make it `pub(crate)` if needed.

- [ ] **Step 5: the daemon.**
  - **Redaction for every secret.** One fold over `runner::redact`, which keeps the `<redacted>` marker and the empty-secret guard (not `crate::redact::redact`, whose marker is `[redacted]`). `redact_value(v, secret: &str)` becomes `redact_value(v, secrets: &[String])` and uses `redact_all`:

```rust
/// `text` with every secret blanked (`runner::redact`'s `<redacted>`; an empty secret is skipped).
fn redact_all(text: &str, secrets: &[String]) -> String {
    secrets.iter().fold(text.to_string(), |t, s| crate::runner::redact(&t, s))
}

/// Every string in `v` (keys too) with every secret blanked.
fn redact_value(v: Value, secrets: &[String]) -> Value {
    match v {
        Value::String(t) => Value::String(redact_all(&t, secrets)),
        Value::Array(a) => Value::Array(a.into_iter().map(|x| redact_value(x, secrets)).collect()),
        Value::Object(o) => Value::Object(o.into_iter().map(|(k, x)| (redact_all(&k, secrets), redact_value(x, secrets))).collect()),
        other => other,
    }
}
```

  Other callers of `redact_value` pass `&[secret.to_string()]`.
  - **The `agent_job` arm of `run_op`.**

```rust
let mut secrets = vec![spec.token.1.clone()];
secrets.extend(spec.worker_mcp.as_ref().map(|m| m.key.clone()));
let out = self.agent_job(&id, spec, &owner).await.map_err(|e| anyhow!(redact_all(&format!("{e:#}"), &secrets)))?;
redact_value(out, &secrets)
```

  - **`Daemon::agent_job`.** After `self.claim_job(&spec.id, &owner.client)?;`, and before the stream sink is built, so the sink can redact the key:

```rust
let mut secrets = vec![spec.token.1.clone()];
let _route = match spec.worker_mcp.take() {
    Some(m) => {
        super::mcp_fwd::check_worker_mcp(&m)?;
        let endpoint = self.ensure_forwarder().await?;
        let guard = self.mcp.add(&m.key, id, &spec.id, &m.servers, owner)?;
        secrets.push(m.key.clone());
        spec.mcp = Some(crate::runner::McpJob { key: m.key, servers: m.servers, endpoint: Some(endpoint), grant: None });
        Some(guard)
    }
    None => None,
};
```

  The line sink becomes `emit(json!({"line": redact_all(line, &secrets)}))`. Right before `self.exec.agent_job(…)`, add `if _route.is_some() { emit(json!({"mcp": "started"})); }`. That is after the worktree turn and every check, so it marks the job's start, not its queueing. `agent_job` must take `self: &Arc<Self>`, which it already does, so `&self.mcp` outlives the job.
  - **`ensure_forwarder`.**

```rust
/// The forwarder's endpoint, its container ensured first (spec §6.2): re-checked at each MCP
/// job's start, since placement is only advisory. Without a host docker (in-process tests)
/// nothing runs, and the agent is the test's own client of the socket.
async fn ensure_forwarder(&self) -> Result<String> {
    let Some(docker) = self.host_docker.clone() else {
        return Ok(format!("http://{}:8080", super::mcp_fwd::forwarder_name(&self.root)?));
    };
    let _one = self.mcp.forwarder.lock().await;
    let (root, live) = (self.root.clone(), self.mcp.live());
    tokio::task::spawn_blocking(move || super::mcp_fwd::ensure_forwarder(&docker, &root, live)).await?
        .map_err(|e| anyhow!("the MCP forwarder: {e:#}"))
}
```

  - Every error message from `check_worker_mcp` starts with `worker_mcp:`, as the test expects.

- [ ] **Step 6: run.** `cargo test -p dat worker::` and `cargo clippy --workspace`.
- [ ] **Step 7: commit** `feat(worker): MCP agent jobs route through the worker's forwarder; the key is redacted`.

---

### Task 9: the laptop's relay answers `McpCall`

**Files:**
- Create: `crates/dat/src/worker/mcp_relay.rs`
- Modify: `crates/dat/src/worker/mod.rs` (`pub mod mcp_relay;`), `crates/dat/src/worker/remote.rs` (`Conn`, `RemoteExecutor`), `crates/dat/src/worker/daemon.rs` (`blob_get` of a stored blob), `crates/dat/src/executor.rs` (`Executor::mcp_restore`), `crates/dat/src/worker/testing.rs` (`FakeHttp`)

**Interfaces:**
- Consumes: Tasks 3, 5, 6, 7 and 8.
- Produces:
  - `mcp_relay::Relay::new(root: &Path, worker: &str, endpoint: String) -> Relay`
  - `Relay::register(&self, op: &str, grant: &str) -> Result<()>`: binds the record to `op`, then answers `op`'s calls
  - `Relay::started(&self, op: &str)`: the grant becomes live (Task 6's `activate_worker_grant`)
  - `Relay::revoke(&self, op: &str)`: forgets `op` and runs `mcp::revoke_worker_op`. Revoke wins: making a grant live and revoking one run under one per-Relay mutex, and a grant is made live only while `op` is still registered, so a cancel or an ack between a call's check and its write can't bring a revoked grant back
  - `Relay::endpoint(&self) -> &str`
  - `Conn::op_once(self: &Arc<Self>, who: &str, id: &str, op: &str, args: &Value, from_seq: u64, on_event: &mut (dyn FnMut(&Arc<Conn>, u64, &Value) -> Result<()> + Send)) -> Result<Option<Result<Value, String>>>`: the one start, follow, events and verdict loop on one connection. `RemoteExecutor::call_on` (seq gate and op state on top), `upload_blob` and `download_blob` all use it; `"follow refused"` stays this side's error (`bail!`), never the op's
  - `Relay::spawn(self: &Arc<Self>, conn: Arc<Conn>, call: McpCall)`: answers off the reader task
  - `Conn::upload_blob(self: &Arc<Self>, data: Arc<Vec<u8>>) -> Result<Option<BlobRef>>`: one connection; `None` when it died
  - `Conn::download_blob(self: &Arc<Self>, args: Value, r: &BlobRef) -> Result<Option<Vec<u8>>>`
  - `RemoteExecutor.relay: Arc<Relay>`, built in `RemoteExecutor::new` with `crate::mcp::agent_endpoint()` and handed to every `Conn::spawn`; `RemoteExecutor::with_mcp_endpoint(self, url: &str) -> Self` (`#[cfg(test)]`) replaces it; `RemoteExecutor::agent_job` sends `worker_mcp` and registers the grant before Start, and drops the grant record again if the job never reaches the worker (stopped while queued, or failing before Start)
  - `RemoteExecutor::ack` and `cancel` revoke the op's grant
  - `Executor::mcp_restore(&self, op: &str, grant: &str) -> Result<()>` (default `Ok(())`; `RemoteExecutor` registers)
  - Daemon `blob_get` args: `{"op": id}` (a stored result, as before) or `{"blob": BlobRef}` (a blob stored for this laptop, taken once)
  - `testing::FakeHttp::start(mode: HttpMode) -> FakeHttp` with `.url`, `.seen() -> Vec<Seen { path, headers, body }>`, and `HttpMode::{Echo, Big(usize), Hang}`

- [ ] **Step 1: write the failing tests.** In `testing.rs`, the fake gateway: a tiny HTTP/1.1 server on `127.0.0.1:0`.

```rust
#[derive(Clone, Copy)]
pub(crate) enum HttpMode {
    /// `{"jsonrpc":"2.0","id":<the request's>,"result":{"echo":<request body length>}}`
    Echo,
    /// A result padded to this many bytes.
    Big(usize),
    /// Reads the request, never answers.
    Hang,
}

#[derive(Debug, Clone)]
pub(crate) struct Seen {
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

pub(crate) struct FakeHttp {
    pub url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl FakeHttp {
    pub async fn start(mode: HttpMode) -> FakeHttp {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(vec![]));
        let s = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = l.accept().await else { return };
                let s = s.clone();
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut r = tokio::io::BufReader::new(r);
                    let mut first = String::new();
                    r.read_line(&mut first).await.unwrap();
                    let path = first.split(' ').nth(1).unwrap_or_default().to_string();
                    let mut headers = vec![];
                    loop {
                        let mut h = String::new();
                        r.read_line(&mut h).await.unwrap();
                        let h = h.trim_end();
                        if h.is_empty() { break; }
                        let (n, v) = h.split_once(':').unwrap();
                        headers.push((n.trim().to_ascii_lowercase(), v.trim().to_string()));
                    }
                    let len: usize = headers.iter().find(|(n, _)| n == "content-length").map_or(0, |(_, v)| v.parse().unwrap());
                    let mut body = vec![0; len];
                    r.read_exact(&mut body).await.unwrap();
                    let id = serde_json::from_slice::<Value>(&body).map(|v| v["id"].clone()).unwrap_or(Value::Null);
                    s.lock().unwrap().push(Seen { path, headers, body: body.clone() });
                    let out = match mode {
                        HttpMode::Hang => return std::future::pending::<()>().await,
                        HttpMode::Echo => json!({"jsonrpc": "2.0", "id": id, "result": {"echo": body.len()}}).to_string(),
                        HttpMode::Big(n) => json!({"jsonrpc": "2.0", "id": id, "result": {"pad": "y".repeat(n)}}).to_string(),
                    };
                    let head = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nSet-Cookie: no\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", out.len());
                    let _ = w.write_all(head.as_bytes()).await;
                    let _ = w.write_all(out.as_bytes()).await;
                });
            }
        });
        FakeHttp { url, seen }
    }

    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}
```

In `remote.rs` tests:

```rust
/// A worker grant on the laptop for server `loki` (deadline `deadline` s), as flow makes it.
fn grant(laptop: &Path, deadline: u64) -> crate::runner::McpJob {
    let cfg: dat_core::mcp::GatewayConfig = serde_yaml::from_str("servers:\n  loki: {url: http://x, tools: {q: {}}}").unwrap();
    let mut a = crate::worker::testing::agent();
    a.timeout_secs = 600;
    let tools = [("loki".to_string(), vec!["q".to_string()])].into();
    let m = crate::mcp::worker_grant(laptop, &cfg, "K-1-lead-x", &a, &tools).unwrap();
    // Short deadlines for tests: rewrite the record's.
    let id = m.grant.clone().unwrap();
    let p = laptop.join(format!("data/mcp/worker/{id}.json"));
    let mut v: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
    v["deadlines"]["loki"] = json!(deadline);
    std::fs::write(&p, v.to_string()).unwrap();
    m
}

async fn mcp_pair(mode: crate::worker::testing::HttpMode) -> (tempfile::TempDir, tempfile::TempDir, daemon::Handle, RemoteExecutor, crate::worker::testing::FakeHttp) {
    let gw = crate::worker::testing::FakeHttp::start(mode).await;
    let (laptop, worker, d, r) = pair().await;
    let r = r.with_mcp_endpoint(&gw.url);
    (laptop, worker, d, r, gw)
}

fn mcp_spec(worker: &Path, m: &crate::runner::McpJob, calls: Value) -> JobSpec {
    let mut spec = job(&lines(1), 0);
    spec.mcp = Some(m.clone());
    spec.input = json!({"mcp_calls": calls, "mcp_socket": crate::worker::mcp_fwd::socket_path(worker)});
    spec
}

#[tokio::test]
async fn an_mcp_call_reaches_the_laptops_gateway_under_its_grant_and_comes_back() {
    let (laptop, worker, _d, r, gw) = mcp_pair(crate::worker::testing::HttpMode::Echo).await;
    let m = grant(laptop.path(), 5);
    let spec = mcp_spec(worker.path(), &m, json!([{"server": "loki", "body": {"jsonrpc": "2.0", "id": 11, "method": "tools/call", "params": {"name": "q"}}}]));
    let exec: &dyn Executor = &r;
    let before = crate::db::now() as u64;
    let out = exec.agent_job(spec, "op-m1", &mut |_, _| {}, Arc::new(|_, _| {})).await.unwrap();
    assert_eq!(out.output.unwrap()["mcp_replies"][0]["result"]["echo"].as_u64().map(|n| n > 0), Some(true));
    let seen = gw.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/loki");
    let h = |n: &str| seen[0].headers.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone());
    assert_eq!(h("host").as_deref(), Some("127.0.0.1"), "the gateway allows only its own host names");
    assert_eq!(h("authorization"), Some(format!("Bearer {}", m.key)));
    let g = crate::mcp::load_worker_grant(laptop.path(), m.grant.as_deref().unwrap()).unwrap();
    assert_eq!(g.op.as_deref(), Some("op-m1"));
    assert!(g.expires.is_some_and(|e| e >= before + 900), "live from the job's start");
    assert!(crate::mcp::grant_path(laptop.path(), &m.key).exists());
    exec.ack("op-m1").unwrap();
    assert!(!crate::mcp::grant_path(laptop.path(), &m.key).exists(), "a confirmed finish revokes it");
    assert!(crate::mcp::load_worker_grant(laptop.path(), m.grant.as_deref().unwrap()).is_err());
    let seq = std::fs::read_dir(laptop.path().join("data/workers/ops")).into_iter().flatten().flatten()
        .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default()).collect::<String>();
    assert!(!seq.contains(&m.key) && !seq.contains("tools/call"), "nothing of the call is kept here either");
}

#[tokio::test]
async fn a_call_that_doesnt_match_the_ops_grant_is_refused_on_the_laptop() {
    let (laptop, _worker, _d, r, gw) = mcp_pair(crate::worker::testing::HttpMode::Echo).await;
    let m = grant(laptop.path(), 5);
    r.relay.register("op-x", m.grant.as_deref().unwrap()).unwrap();
    let conn = r.conn().await.unwrap();
    let call = |op: &str, server: &str, key: &str| McpCall { req: "q1".into(), op: op.into(), server: server.into(),
        headers: vec![("authorization".into(), format!("Bearer {key}"))], body: B64.encode(br#"{"id":1}"#), blob: None };
    for (op, server, key) in [("op-y", "loki", m.key.as_str()), ("op-x", "other", m.key.as_str()), ("op-x", "loki", "stolen-key-0123456789")] {
        let reply = r.relay.answer(&conn, call(op, server, key)).await;
        let v: Value = serde_json::from_slice(&B64.decode(&reply.body).unwrap()).unwrap();
        assert_eq!(v["error"]["code"], json!(dat_core::mcp::REFUSED), "{op} {server}");
    }
    assert!(gw.seen().is_empty(), "nothing reached the gateway");
}

#[tokio::test]
async fn the_relay_sends_exactly_the_grants_key_and_refuses_a_second_authorization() {
    let (laptop, _worker, _d, r, gw) = mcp_pair(crate::worker::testing::HttpMode::Echo).await;
    let m = grant(laptop.path(), 5);
    r.relay.register("op-x", m.grant.as_deref().unwrap()).unwrap();
    let conn = r.conn().await.unwrap();
    let call = |headers: Vec<(String, String)>| McpCall { req: "q1".into(), op: "op-x".into(), server: "loki".into(), headers, body: B64.encode(br#"{"id":1}"#), blob: None };
    let auth = |k: &str| ("Authorization".to_string(), format!("Bearer {k}"));
    // Two Authorization headers, the grant's first: refused, nothing sent.
    let reply = r.relay.answer(&conn, call(vec![auth(&m.key), auth("someone-elses-key-0123456789")])).await;
    let v: Value = serde_json::from_slice(&B64.decode(&reply.body).unwrap()).unwrap();
    assert_eq!(v["error"]["code"], json!(dat_core::mcp::REFUSED));
    assert!(gw.seen().is_empty());
    // One: the gateway sees the grant's key, once.
    r.relay.answer(&conn, call(vec![auth(&m.key)])).await;
    let seen = gw.seen();
    let auths: Vec<_> = seen[0].headers.iter().filter(|(k, _)| k == "authorization").collect();
    assert_eq!(auths.len(), 1);
    assert_eq!(auths[0].1, format!("Bearer {}", m.key));
}

#[tokio::test]
async fn mcp_bodies_over_one_mib_travel_as_blobs_both_ways() {
    let (laptop, worker, _d, r, gw) = mcp_pair(crate::worker::testing::HttpMode::Big(3 << 20)).await;
    let m = grant(laptop.path(), 5);
    let pad = "z".repeat(2 << 20);
    let spec = mcp_spec(worker.path(), &m, json!([{"server": "loki", "body": {"jsonrpc": "2.0", "id": 1, "params": {"pad": pad}}}]));
    let exec: &dyn Executor = &r;
    let out = exec.agent_job(spec, "op-big-mcp", &mut |_, _| {}, Arc::new(|_, _| {})).await.unwrap();
    assert_eq!(out.output.unwrap()["mcp_replies"][0]["result"]["pad"].as_str().map(str::len), Some(3 << 20));
    assert!(gw.seen()[0].body.len() > 2 << 20, "the gateway got the whole request");
    assert_eq!(std::fs::read_dir(worker.path().join("data/worker/blobs")).map_or(0, |d| d.count()), 0, "both blobs taken");
}

#[tokio::test]
async fn a_gateway_that_never_answers_gives_outcome_unknown_once() {
    let (laptop, worker, _d, r, gw) = mcp_pair(crate::worker::testing::HttpMode::Hang).await;
    let m = grant(laptop.path(), 1);
    let spec = mcp_spec(worker.path(), &m, json!([{"server": "loki", "body": {"jsonrpc": "2.0", "id": 4, "method": "tools/call"}}]));
    let exec: &dyn Executor = &r;
    let out = exec.agent_job(spec, "op-hang", &mut |_, _| {}, Arc::new(|_, _| {})).await.unwrap();
    assert_eq!(out.output.unwrap()["mcp_replies"][0]["error"]["code"], json!(dat_core::mcp::OUTCOME_UNKNOWN));
    assert_eq!(gw.seen().len(), 1, "sent once, never again");
}

#[tokio::test]
async fn a_queued_mcp_job_holds_no_live_grant() {
    let (laptop, worker) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let _d = daemon::spawn(worker.path(), "w", Arc::new(FakeExecutor), "/nonexistent/dat".into()).await.unwrap();
    let gw = crate::worker::testing::FakeHttp::start(crate::worker::testing::HttpMode::Echo).await;
    let r = Arc::new(RemoteExecutor::new("w", laptop.path(), Transport::Unix(socket_path(worker.path())), 1).unwrap()
        .with_timing(fast()).with_mcp_endpoint(&gw.url));
    // One job slot: a slow job holds it.
    let (r1, slow) = (r.clone(), job(&lines(20), 100));
    let first = tokio::spawn(async move { (&*r1 as &dyn Executor).agent_job(slow, "op-slow", &mut |_, _| {}, Arc::new(|_, _| {})).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let m = grant(laptop.path(), 5);
    let mut spec = mcp_spec(worker.path(), &m, json!([{"server": "loki", "body": {"id": 1}}]));
    spec.id = "job-2".into(); // its own job dir and transcript, apart from the slow job's "job-1"
    let (r2, key) = (r.clone(), m.key.clone());
    let queued_at = crate::db::now() as u64;
    let second = tokio::spawn(async move { (&*r2 as &dyn Executor).agent_job(spec, "op-queued", &mut |_, _| {}, Arc::new(|_, _| {})).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!crate::mcp::grant_path(laptop.path(), &key).exists(), "queued: no live grant, so no expiry runs");
    let queued = crate::mcp::load_worker_grant(laptop.path(), m.grant.as_deref().unwrap()).unwrap();
    assert_eq!(queued.op.as_deref(), Some("op-queued"), "bound to its op while it waits");
    assert_eq!(queued.expires, None, "bound, not live");
    first.await.unwrap().unwrap();
    second.await.unwrap().unwrap();
    // The slow job ran ~2 s after `queued_at`: an expiry from the start is at least 1 s later.
    let g = crate::mcp::load_worker_grant(laptop.path(), m.grant.as_deref().unwrap()).unwrap();
    assert!(g.expires.unwrap() > queued_at + 600 + 300, "expiry from the start, after the wait");
}

#[tokio::test]
async fn a_queued_mcp_job_that_is_stopped_forgets_its_grant_record() {
    let (laptop, worker) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let _d = daemon::spawn(worker.path(), "w", Arc::new(FakeExecutor), "/nonexistent/dat".into()).await.unwrap();
    let gw = crate::worker::testing::FakeHttp::start(crate::worker::testing::HttpMode::Echo).await;
    let r = Arc::new(RemoteExecutor::new("w", laptop.path(), Transport::Unix(socket_path(worker.path())), 1).unwrap()
        .with_timing(fast()).with_mcp_endpoint(&gw.url));
    let (r1, slow) = (r.clone(), job(&lines(20), 100));
    let first = tokio::spawn(async move { (&*r1 as &dyn Executor).agent_job(slow, "op-slow", &mut |_, _| {}, Arc::new(|_, _| {})).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let m = grant(laptop.path(), 5);
    let mut spec = mcp_spec(worker.path(), &m, json!([{"server": "loki", "body": {"id": 1}}]));
    spec.id = "job-2".into();
    let r2 = r.clone();
    let second = tokio::spawn(async move { (&*r2 as &dyn Executor).agent_job(spec, "op-queued", &mut |_, _| {}, Arc::new(|_, _| {})).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(crate::mcp::load_worker_grant(laptop.path(), m.grant.as_deref().unwrap()).unwrap().op.as_deref(), Some("op-queued"));
    second.abort(); // a stop while it waits for the job slot: no worker op yet, so no cancel either
    let _ = second.await;
    assert!(crate::mcp::load_worker_grant(laptop.path(), m.grant.as_deref().unwrap()).is_err(), "the bound record goes with the job");
    first.await.unwrap().unwrap();
}

#[test]
fn the_default_relay_answers_through_the_agent_listener_not_the_hosts_gateway_port() {
    let laptop = tempfile::tempdir().unwrap();
    let r = RemoteExecutor::new("w", laptop.path(), Transport::Command(vec!["true".into()]), 1).unwrap();
    assert_eq!(r.relay.endpoint(), "http://127.0.0.1:8782");
    assert_eq!(r.relay.endpoint(), crate::mcp::agent_endpoint());
    assert!(!r.relay.endpoint().contains("8781"), "8781 answers the host's own agents");
}

#[tokio::test]
async fn a_revoke_that_wins_the_race_leaves_no_live_grant() {
    let laptop = tempfile::tempdir().unwrap();
    let m = grant(laptop.path(), 5);
    let relay = Arc::new(super::mcp_relay::Relay::new(laptop.path(), "w", "http://127.0.0.1:1".into()));
    relay.register("op-r", m.grant.as_deref().unwrap()).unwrap();
    relay.revoke("op-r");
    relay.started("op-r"); // a late `started` for a revoked op
    assert!(!crate::mcp::grant_path(laptop.path(), &m.key).exists());
    assert!(crate::mcp::load_worker_grant(laptop.path(), m.grant.as_deref().unwrap()).is_err());
}
```

`r.relay` and `Relay::answer` are `pub(crate)` for these tests. `use super::proto::McpCall;` and `B64` in the test module.

- [ ] **Step 2: run them.** `cargo test -p dat an_mcp_call a_call_that mcp_bodies a_gateway_that a_queued_mcp_job` fails to compile.

- [ ] **Step 3: `mcp_relay.rs`.**

```rust
//! The laptop's side of a worker's live MCP calls (run host spec §6.2). `RemoteExecutor`
//! registers each MCP op's grant before Start. Each `McpCall` the worker sends is checked
//! against it (op, key, server), sent to this machine's gateway agent listener
//! (`mcp::agent_endpoint`, 127.0.0.1:8782) and answered with one `McpReply` on the same
//! connection. Nothing is retried and nothing is stored; logs name IDs only. The laptop sends
//! the grant's own key and no other Authorization header, and its client ignores proxy
//! settings (the key goes to 127.0.0.1 only).

use super::proto::{self, McpCall, McpReply, Msg};
use super::remote::Conn;
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use dat_core::mcp::{self as m};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Semaphore;

struct Auth {
    grant: String,
    key: String,
    servers: Vec<String>,
    deadlines: BTreeMap<String, u64>,
    slots: Arc<Semaphore>,
    live: AtomicBool,
}

pub struct Relay {
    root: PathBuf,
    worker: String,
    endpoint: String,
    http: reqwest::Client,
    auths: Mutex<HashMap<String, Arc<Auth>>>,
    /// Held while a grant is made live and while one is revoked, so a revoke can't be undone
    /// by a call that checked its auth just before. Taken before `auths`, never after.
    gate: Mutex<()>,
}

impl Relay {
    pub fn new(root: &Path, worker: &str, endpoint: String) -> Relay {
        // `no_proxy`: the bearer key must not go through a proxy from HTTP(S)_PROXY.
        let http = reqwest::Client::builder().no_proxy().build().expect("a reqwest client");
        Relay { root: root.into(), worker: worker.into(), endpoint, http, auths: Mutex::new(HashMap::new()), gate: Mutex::new(()) }
    }

    pub(crate) fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn register(&self, op: &str, grant: &str) -> anyhow::Result<()> {
        let _gate = self.gate.lock().unwrap();
        let g = crate::mcp::bind_worker_grant(&self.root, grant, op)?;
        let live = g.expires.is_some();
        self.auths.lock().unwrap().insert(op.into(), Arc::new(Auth { grant: grant.into(), key: g.key, servers: g.tools.keys().cloned().collect(),
            deadlines: g.deadlines, slots: Arc::new(Semaphore::new(super::mcp_fwd::IN_FLIGHT)), live: AtomicBool::new(live) }));
        // A restored grant that was live already gets its file back if it went missing.
        if live {
            crate::mcp::activate_worker_grant(&self.root, grant, crate::db::now() as u64)?;
        }
        Ok(())
    }

    /// The worker started op `op`'s job: its grant's expiry runs from now.
    pub fn started(&self, op: &str) {
        let Some(a) = self.auths.lock().unwrap().get(op).cloned() else { return };
        self.activate(op, &a);
    }

    /// Makes `a` live, unless `op` was revoked (or re-registered) meanwhile: the check and the
    /// write are one step under `gate`, and so is `revoke`, so a revoke always wins.
    fn activate(&self, op: &str, a: &Arc<Auth>) {
        let _gate = self.gate.lock().unwrap();
        if !self.auths.lock().unwrap().get(op).is_some_and(|cur| Arc::ptr_eq(cur, a)) {
            return;
        }
        if !a.live.swap(true, Ordering::SeqCst) {
            if let Err(e) = crate::mcp::activate_worker_grant(&self.root, &a.grant, crate::db::now() as u64) {
                eprintln!("worker {}: MCP grant {}: {e:#}", self.worker, a.grant);
            }
        }
    }

    pub fn revoke(&self, op: &str) {
        let _gate = self.gate.lock().unwrap();
        self.auths.lock().unwrap().remove(op);
        crate::mcp::revoke_worker_op(&self.root, op);
    }

    pub fn spawn(self: &Arc<Self>, conn: Arc<Conn>, call: McpCall) {
        let this = self.clone();
        tokio::spawn(async move {
            let reply = this.answer(&conn, call).await;
            let _ = conn.send(Msg::McpReply(reply)).await;
        });
    }

    fn refused(&self, call: &McpCall, why: &str) -> McpReply {
        eprintln!("worker {}: MCP call refused: op {} request {} server {}: {why}", self.worker, call.op, call.req, call.server);
        McpReply::rpc(&call.req, &B64.decode(&call.body).unwrap_or_default(), m::REFUSED, &format!("dat: {why}"))
    }

    pub(crate) async fn answer(&self, conn: &Arc<Conn>, call: McpCall) -> McpReply {
        let Some(auth) = self.auths.lock().unwrap().get(&call.op).cloned() else {
            return self.refused(&call, "this job has no MCP grant on the laptop");
        };
        // Exactly one Authorization header, and it is the grant's key. The request is rebuilt
        // below with that key alone, so nothing else the worker sent can ride along.
        let authorizations = call.headers.iter().filter(|(n, _)| n.eq_ignore_ascii_case("authorization")).count();
        if authorizations != 1 || m::bearer(&call.headers) != Some(auth.key.as_str()) || !auth.servers.contains(&call.server) {
            return self.refused(&call, "this call doesn't match the job's MCP grant");
        }
        let Ok(_slot) = auth.slots.clone().try_acquire_owned() else {
            return self.refused(&call, "at most 4 MCP calls at once per job");
        };
        self.activate(&call.op, &auth);
        let body = match &call.blob {
            None => match B64.decode(&call.body) {
                Ok(b) => b,
                Err(_) => return self.refused(&call, "a malformed MCP request"),
            },
            Some(r) => match conn.download_blob(serde_json::json!({"blob": r}), r).await {
                Ok(Some(b)) => b,
                _ => return McpReply::rpc(&call.req, b"", m::NOT_MADE, m::NOT_MADE_TEXT),
            },
        };
        let deadline = Duration::from_secs(auth.deadlines.get(&call.server).copied().unwrap_or(89));
        let mut rq = self.http.post(format!("{}/{}", self.endpoint, call.server))
            .header(reqwest::header::HOST, "127.0.0.1").bearer_auth(&auth.key).timeout(deadline).body(body.clone());
        for (n, v) in call.headers.iter().filter(|(n, _)| m::fwd_request_header(n) && !n.eq_ignore_ascii_case("authorization")) {
            rq = rq.header(n.as_str(), v.as_str());
        }
        let resp = match rq.send().await {
            Ok(r) => r,
            Err(e) if e.is_connect() => {
                eprintln!("worker {}: MCP request {}: the gateway's agent listener isn't answering", self.worker, call.req);
                return McpReply::rpc(&call.req, &body, m::NOT_MADE, "dat: the laptop's MCP gateway isn't answering; this MCP call was not made.");
            }
            Err(_) => return McpReply::rpc(&call.req, &body, m::OUTCOME_UNKNOWN, m::OUTCOME_UNKNOWN_TEXT),
        };
        let status = resp.status().as_u16();
        let headers: Vec<(String, String)> = resp.headers().iter().filter(|(n, _)| m::fwd_reply_header(n.as_str()))
            .filter_map(|(n, v)| Some((n.as_str().to_string(), v.to_str().ok()?.to_string()))).collect();
        let Some(answer) = read_capped(resp, m::FWD_BODY_MAX).await else {
            return McpReply::rpc(&call.req, &body, m::OUTCOME_UNKNOWN, m::OUTCOME_UNKNOWN_TEXT);
        };
        if answer.len() <= proto::BLOB_INLINE_MAX {
            return McpReply { req: call.req, status, headers, body: B64.encode(&answer), blob: None };
        }
        match conn.upload_blob(Arc::new(answer)).await {
            Ok(Some(r)) => McpReply { req: call.req, status, headers, body: String::new(), blob: Some(r) },
            _ => McpReply::rpc(&call.req, &body, m::OUTCOME_UNKNOWN, m::OUTCOME_UNKNOWN_TEXT),
        }
    }
}

/// The response body; `None` when it is over `max` bytes or breaks off.
async fn read_capped(mut resp: reqwest::Response, max: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) if out.len() + chunk.len() <= max => out.extend_from_slice(&chunk),
            Ok(Some(_)) | Err(_) => return None,
            Ok(None) => return Some(out),
        }
    }
}
```

`McpReply::rpc` gets the request body so the error carries the request's JSON-RPC id.

- [ ] **Step 4: `remote.rs`.**
  - **`RemoteExecutor`.** A new field `pub(crate) relay: Arc<super::mcp_relay::Relay>`. In `RemoteExecutor::new`, in the struct literal:

```rust
relay: Arc::new(super::mcp_relay::Relay::new(root, name, crate::mcp::agent_endpoint())),
```

  and next to `with_relay_exe`:

```rust
#[cfg(test)]
pub fn with_mcp_endpoint(mut self, url: &str) -> Self {
    self.relay = Arc::new(super::mcp_relay::Relay::new(&self.root, &self.name, url.to_string()));
    self
}
```

  - **`Conn`.** It gets `relay: Option<Arc<super::mcp_relay::Relay>>`, a new last argument of `Conn::spawn`. `RemoteExecutor::open` (the only caller) ends with `Ok(Conn::spawn(r, w, child, pid_file, Some(self.relay.clone())))`; a `None` relay would only log, and the agent would wait 95 s for "outcome unknown". `Conn::read` and `Conn::route` take `self: &Arc<Self>` (the reader task already holds an `Arc`). In `route`:

```rust
Msg::McpCall(call) => match &self.relay {
    Some(r) => r.spawn(self.clone(), call),
    None => eprintln!("worker connection: an MCP call (request {}) on a connection without a relay", call.req),
},
```

  - **The blob helpers move to `Conn`.** Each attempt of `put_blob`'s and `get_blob`'s loops moves into a method on `Conn`. `RemoteExecutor::put_blob` and `get_blob` keep their three attempts, each on `self.conn().await?`.

```rust
impl Conn {
    /// Runs `op` on this connection only, to its verdict: `None` when the connection died
    /// first, `Some(Err(e))` when the worker's verdict is `e`. The one start, follow
    /// (from `from_seq`), event and result loop: `RemoteExecutor::call_on` and the blob
    /// helpers all run it. `on_event` sees each event with its seq. A `"follow refused"` is
    /// this side's failure (the op runs on), so it is an `Err` here, never the op's verdict.
    pub(crate) async fn op_once(self: &Arc<Self>, who: &str, id: &str, op: &str, args: &Value, from_seq: u64,
        on_event: &mut (dyn FnMut(&Arc<Conn>, u64, &Value) -> Result<()> + Send)) -> Result<Option<Result<Value, String>>> {
        let Ok(_follow) = self.follows.acquire().await else { return Ok(None) };
        let mut rx = self.subscribe(id);
        let result = async {
            let Some(started) = self.start_op(id, op, args).await else { return Ok(None) };
            if let Msg::Started { status, .. } = &started {
                if let Some(e) = status.strip_prefix("error: ") {
                    return Ok(Some(Err(format!("{op}: {e}"))));
                }
            }
            if !self.send(Msg::Follow { id: id.into(), from_seq }).await {
                return Ok(None);
            }
            while let Some(m) = rx.recv().await {
                match m {
                    Msg::Event { seq, data, .. } => on_event(self, seq, &data)?,
                    Msg::Result { ok, err, .. } => {
                        return match err {
                            // Not about the op, which runs on: this side's failure.
                            Some(e) if e.starts_with("follow refused") => bail!("worker {who}: {e}"),
                            Some(e) => Ok(Some(Err(e))),
                            None => Ok(Some(Ok(ok.unwrap_or(Value::Null)))),
                        };
                    }
                    _ => {}
                }
            }
            Ok(None)
        }.await;
        self.unsubscribe(id);
        result
    }

    /// Uploads `data` as a new blob on this connection (`blob_put`). `None`: the connection
    /// died first. `Err`: the worker refused it (size, digest, slots), or its tunnel failed
    /// (`Transient`). The upload's chunks come from its session only, so a dead connection
    /// leaves the worker nothing to finish.
    pub(crate) async fn upload_blob(self: &Arc<Self>, data: Arc<Vec<u8>>) -> Result<Option<proto::BlobRef>> {
        ensure!(data.len() as u64 <= proto::BLOB_MAX, "{} bytes is over the 256 MiB blob limit", data.len());
        let r = proto::BlobRef::of(&runner::random_key()?, &data);
        let op = runner::random_key()?;
        let mut cancel = CancelOnDrop { conn: self.clone(), op: op.clone(), armed: true };
        // The attempt's chunk sender: it stops with the attempt, however that ends.
        let mut sender = AbortOnDrop(None);
        let res = self.op_once("blob_put", &op, "blob_put", &serde_json::to_value(&r)?, 0, &mut |conn, _, ev| {
            if let Some(e) = ev.get("tunnel_error") {
                return Err(Transient(format!("the blob tunnel failed: {}", e["error"].as_str().unwrap_or_default())).into());
            }
            if ev["blob"] == "send" {
                ensure!(sender.0.is_none(), "the worker asked for the blob twice");
                let (tx, id, data) = (conn.sender(), op.clone(), data.clone());
                sender.0 = Some(tokio::spawn(async move {
                    let mut seq = 0;
                    for piece in data.chunks(FILES_CHUNK) {
                        if tx.send(Msg::chunk(&id, seq, piece)).await.is_err() {
                            return;
                        }
                        seq += 1;
                    }
                    let _ = tx.send(Msg::chunk_eof(&id, seq)).await;
                }).abort_handle());
            }
            Ok(())
        }).await;
        drop(sender);
        match res? {
            Some(Ok(_)) => {
                cancel.armed = false;
                Ok(Some(r))
            }
            Some(Err(e)) => {
                cancel.armed = false;
                Err(anyhow::anyhow!(e))
            }
            None => Ok(None),
        }
    }

    /// A blob through a tunnel named by a new op (`blob_get` with `args`), size and digest
    /// checked. `None`: the connection died first. An incomplete or changed blob is `Transient`.
    pub(crate) async fn download_blob(self: &Arc<Self>, args: Value, r: &proto::BlobRef) -> Result<Option<Vec<u8>>> {
        r.check()?;
        let id = runner::random_key()?;
        let (tx, mut rx) = mpsc::channel(TUNNEL_CAP);
        self.tunnels.lock().unwrap().insert(id.clone(), tx);
        let size = r.size;
        let collect = async move {
            let mut out = Vec::new();
            while let Some(Some(b)) = rx.recv().await {
                ensure!((out.len() + b.len()) as u64 <= size, "more bytes than the blob's {size}");
                out.extend_from_slice(&b);
            }
            Ok::<_, anyhow::Error>(out)
        };
        let run = self.op_once("blob_get", &id, "blob_get", &args, 0, &mut |_, _, _| Ok(()));
        let (bytes, verdict) = tokio::join!(tokio::time::timeout(Duration::from_secs(600), collect), run);
        self.close_tunnel(&id);
        match (verdict?, bytes) {
            (Some(Ok(_)), Ok(Ok(b))) if b.len() as u64 == r.size && proto::sha256_hex(&b) == r.sha256 => Ok(Some(b)),
            (Some(Err(e)), _) => Err(anyhow::anyhow!(e)),
            (None, _) => Ok(None),
            _ => Err(Transient(format!("blob {} arrived incomplete or changed", r.id)).into()),
        }
    }
}

/// Cancels a one-connection op (`upload_blob`) whose caller went away; best effort, since the
/// op dies with its connection anyway.
struct CancelOnDrop {
    conn: Arc<Conn>,
    op: String,
    armed: bool,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.conn.tx.try_send(Msg::Cancel { id: self.op.clone() });
        }
    }
}
```

  **`RemoteExecutor::call_on` becomes a thin wrapper over `Conn::op_once`**: it keeps the seq gate and the op state, and the loop above is the only copy. Its body:

```rust
async fn call_on(&self, conn: &Arc<Conn>, id: &str, op: &str, args: &Value, gate: &mut SeqGate, mut state: Option<&mut OpState>,
    on_event: &mut (dyn FnMut(&Arc<Conn>, &Value) -> Result<Option<u64>> + Send)) -> Result<Option<Verdict>> {
    let from_seq = gate.next;
    let verdict = conn.op_once(&self.name, id, op, args, from_seq, &mut |conn, seq, data| {
        if gate.accept(seq)? {
            let offset = on_event(conn, data)?;
            if let Some(st) = state.as_deref_mut() {
                st.next = gate.next;
                if offset.is_some() {
                    st.offset = offset;
                }
                self.save_state(id, st)?;
            }
        }
        Ok(())
    }).await?;
    Ok(verdict.map(|v| match v {
        Ok(v) => Verdict::Ok(v),
        Err(e) => Verdict::Err(e),
    }))
}
```

  Its callers are unchanged. The `"follow refused"` `bail!` now lives only in `op_once`: delete the copy in `call_on`, so a refused follow stays this side's error and `put_blob`'s retry semantics don't change.

  `RemoteExecutor::put_blob` keeps its three attempts. Each runs `self.conn().await?.upload_blob(data.clone())`:
  - `Ok(Some(r))` returns `r`;
  - `Ok(None)` (after `conn.kill()`) and `Err(e)` with `e.downcast_ref::<Transient>()` are retried;
  - any other `Err(e)` returns `Err(remote_error(&self.name, &format!("{e:#}")))`.

  `RemoteExecutor::get_blob` does the same with `download_blob(json!({"op": r.id}), r)`. `call_once` stays for its other callers. The relay uses one attempt and never retries.

  - **`RemoteExecutor::agent_job`.** After the `big_input` block and before `let args = serde_json::to_value(&spec)?` (the `worker_mcp` must be in `args`):

```rust
let mut unstarted = None;
if let Some(m) = spec.mcp.as_ref() {
    let grant = m.grant.as_deref().with_context(|| format!("worker {}: an MCP job without a laptop grant record", self.name))?;
    // Bound and answered before Start: the op may call as soon as its container runs.
    self.relay.register(op, grant)?;
    // Until the job is on the worker, nothing else would revoke this: a stop while it waits
    // for a job slot never reaches `cancel_or_defer`. `follow_job` disarms it once
    // `call_inner` (and its `CancelGuard`) owns the op.
    unstarted = Some(UnstartedMcp { relay: &self.relay, op, armed: std::sync::atomic::AtomicBool::new(true) });
    spec.worker_mcp = Some(crate::executor::WorkerMcp { key: m.key.clone(), servers: m.servers.clone(), endpoint: String::new() });
}
```

```rust
/// Forgets an op's grant record when its job never reached the worker (dropped while queued,
/// or failed before Start). No grant file is live by then; this removes the bound record.
struct UnstartedMcp<'a> {
    relay: &'a super::mcp_relay::Relay,
    op: &'a str,
    armed: std::sync::atomic::AtomicBool,
}

impl UnstartedMcp<'_> {
    fn disarm(&self) {
        self.armed.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Drop for UnstartedMcp<'_> {
    fn drop(&mut self) {
        if self.armed.load(std::sync::atomic::Ordering::SeqCst) {
            self.relay.revoke(self.op);
        }
    }
}
```

  `follow_job` takes `unstarted: Option<&UnstartedMcp<'_>>` as a new last argument (`resume_job` passes `None`) and calls `if let Some(u) = unstarted { u.disarm(); }` right before `self.call_inner(op, "agent_job", ...)`. `agent_job` ends with `self.follow_job(op, &spec.id, args, big_input, on_line, &sink, unstarted.as_ref()).await`; the guard lives to the end of that call.

  - **`follow_job`'s event closure.** First, `if data.get("mcp").is_some_and(|v| v == "started") { self.relay.started(op); return Ok(None); }`.
  - **`ack(op)`.** It calls `self.relay.revoke(op)`, then `self.remove_seq(op)`. **`cancel_or_defer(op)`** calls `self.relay.revoke(op)` first: a stop or a stale op ends the grant at once, even before the worker hears.
  - **`impl Executor for RemoteExecutor`.** Add `fn mcp_restore(&self, op: &str, grant: &str) -> Result<()> { self.relay.register(op, grant) }`.
- [ ] **Step 5: `executor.rs`.** In `trait Executor`, after `ack`:

```rust
/// Before following op `op` after a restart: its MCP grant (`RemoteOp.mcp_grant`) answers its
/// calls again, with the same key, expiry and budget (run host spec §6.2). Only workers have any.
fn mcp_restore(&self, _op: &str, _grant: &str) -> Result<()> {
    Ok(())
}
```

- [ ] **Step 6: the daemon's `blob_get`.**

```rust
"blob_get" => {
    #[derive(Deserialize)]
    struct GetArgs {
        #[serde(default)]
        op: Option<String>,
        #[serde(default)]
        blob: Option<proto::BlobRef>,
    }
    let g: GetArgs = args(&op, a)?;
    let (reader, size): (Box<dyn tokio::io::AsyncRead + Send + Unpin>, u64) = match (g.op, g.blob) {
        (Some(o), None) => {
            let path = self.ops.blob_path(&o)?;
            let file = tokio::fs::File::open(&path).await.map_err(|_| anyhow!("op {o} has no stored result blob"))?;
            let size = file.metadata().await?.len();
            (Box::new(file), size)
        }
        // A blob this worker stored for this laptop (an MCP request body): taken once.
        (None, Some(r)) => {
            let (root, client) = (self.root.clone(), owner.client.clone());
            let bytes = tokio::task::spawn_blocking(move || super::blobs::take(&root, &r, &client)).await??;
            let size = bytes.len() as u64;
            (Box::new(std::io::Cursor::new(bytes)), size)
        }
        _ => bail!("blob_get: name an op or a blob"),
    };
    tunnel::pump_out(id.clone(), reader, owner.tx.clone()).await;
    json!({"size": size})
}
```

- [ ] **Step 7: run.** `cargo test -p dat worker::` (blob tests included) and `cargo clippy --workspace`.
- [ ] **Step 8: commit** `feat(worker): the laptop relays worker MCP calls to its gateway under the op's grant`.

---

### Task 10: `dat/mcp` in worker setup and the stale-image guard

**Files:**
- Modify: `crates/dat/src/worker/setup.rs` (`mcp_binary`, `prebuilt_binary`, `context_for`, `images`), `crates/dat/src/worker/stale.rs` (`PREBUILT`, `prebuilt_digest`, `record_prebuilt_digest`, `expected`, `verdict`, `needed`), `crates/dat/src/worker/status.rs` (`SETUP_IMAGES`), `crates/dat/src/worker/testing.rs` (`laptop_with_images`), `docs/MANUAL.md` (§8, "Set it up", step 3)

**Interfaces:**
- Produces:
  - `status::SETUP_IMAGES` gains `"dat/mcp"` (after `dat/proxy`)
  - `setup::mcp_binary(root) -> Result<PathBuf>`: `images/mcp/dat-mcp`, else `dat-mcp` beside `dat`
  - `setup::prebuilt_binary(root, image) -> Result<PathBuf>`: the binary of `dat/proxy` or `dat/mcp`
  - `setup::context_for(root, image, bin: &Path)` (renamed parameter); its `dat/mcp` context is `images/mcp/prebuilt.Dockerfile` + `dat-mcp` (0755)
  - `stale::PREBUILT: &[&str] = &["dat/proxy", "dat/mcp"]`, judged only on this laptop's arch
  - `stale::prebuilt_digest(root, name, image) -> Option<String>` and `stale::record_prebuilt_digest(root, name, image, digest)`, replacing the proxy-only pair
  - `stale::needed(root, p, repo)` adds `dat/mcp` when a role in `config/agents.yaml` has `mcp:` entries, or the repository (any repository, without one) has `mcp:` entries

- [ ] **Step 1: write the failing tests.** In `stale.rs` tests:

```rust
#[test]
fn dat_mcp_is_needed_only_where_live_calls_can_happen() {
    let tmp = tempfile::tempdir().unwrap();
    crate::profile::test_bundle(tmp.path(), "", "a: {vcs: local, source: /x, base: master}\nb: {vcs: local, source: /x, base: master, mcp: ['loki:*']}\n");
    std::fs::create_dir_all(tmp.path().join("config")).unwrap();
    std::fs::write(tmp.path().join("config/agents.yaml"), "agents:\n  lead: {model: sonnet, prefetch: snap}\n").unwrap();
    let p = crate::profile::load(tmp.path(), "t").unwrap();
    assert!(!needed(tmp.path(), &p, Some("a")).contains("dat/mcp"), "prefetch runs on the laptop");
    assert!(needed(tmp.path(), &p, Some("b")).contains("dat/mcp"));
    assert!(needed(tmp.path(), &p, None).contains("dat/mcp"), "before the repo is known: any repository's");
    std::fs::write(tmp.path().join("config/agents.yaml"), "agents:\n  lead: {model: sonnet, mcp: ['loki:q']}\n").unwrap();
    assert!(needed(tmp.path(), &p, Some("a")).contains("dat/mcp"));
}

#[test]
fn dat_mcp_is_judged_like_dat_proxy() {
    let tmp = tempfile::tempdir().unwrap();
    crate::worker::testing::laptop_with_images(tmp.path());
    let want = expected(tmp.path(), "w");
    assert!(want.contains_key("dat/mcp"), "{want:?}");
    let mut cap = Capacity { docker: Some("28.0".into()), arch: "riscv64".into(), ..Default::default() };
    cap.images = want.iter().filter(|(i, _)| *i != "dat/mcp" && *i != "dat/proxy").map(|(i, d)| (i.clone(), d.clone())).collect();
    assert_eq!(verdict(&want, &cap), Verdict::Fresh, "another arch: neither prebuilt image is judged");
    cap.arch = std::env::consts::ARCH.into();
    let Verdict::Stale(s) = verdict(&want, &cap) else { panic!() };
    assert!(s.contains(&"dat/mcp".to_string()));
}
```

In `setup.rs` tests, next to the `context_for` test that checks the `dat-proxy` entry:

```rust
#[test]
fn the_mcp_context_carries_the_prebuilt_binary() {
    let root = tempfile::tempdir().unwrap();
    crate::worker::testing::laptop_with_images(root.path());
    let bin = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(bin.path(), b"mcp").unwrap();
    let c = context_for(root.path(), "dat/mcp", bin.path()).unwrap();
    assert!(c.tar.windows(7).any(|w| w == b"dat-mcp"));
    assert_ne!(c.digest, context_for(root.path(), "dat/proxy", bin.path()).unwrap().digest);
}
```

`laptop_with_images` writes `images/mcp/prebuilt.Dockerfile` and `images/mcp/dat-mcp` too (add them beside its proxy files).

- [ ] **Step 2: run.** `cargo test -p dat stale:: setup::` fails.
- [ ] **Step 3: implement.**
  - **`status.rs`.** `SETUP_IMAGES = &["dat/box", "dat/egress", "dat/proxy", "dat/mcp", "dat/agent-base", "dat/agent-playwright"]`. The doctor rows (`checks`) list it like the others.
  - **`setup.rs`.**

```rust
/// This laptop's dat-mcp binary: beside the Dockerfile of a deb/rpm install, else beside dat.
pub fn mcp_binary(root: &Path) -> Result<PathBuf> {
    let beside = std::env::current_exe().ok().and_then(|e| Some(e.parent()?.join("dat-mcp")));
    [Some(root.join("images/mcp/dat-mcp")), beside].into_iter().flatten().find(|p| p.is_file())
        .context("no dat-mcp binary in images/mcp or beside dat: `cargo build -p dat-mcp`")
}

/// The binary a prebuilt image's context carries.
pub fn prebuilt_binary(root: &Path, image: &str) -> Result<PathBuf> {
    match image {
        "dat/mcp" => mcp_binary(root),
        _ => proxy_binary(root),
    }
}
```

  `context_for` gets the arm:

```rust
"dat/mcp" => {
    let bin = std::fs::read(bin).with_context(|| bin.display().to_string())?;
    ustar(&[("Dockerfile", 0o644, &read("images/mcp/prebuilt.Dockerfile")?), ("dat-mcp", 0o755, &bin)])
}
```

  - **`images`.** For any `image` in `stale::PREBUILT`, the arch refusal names that image, its binary, and its source Dockerfile (`images/proxy/Dockerfile` or `images/mcp/Dockerfile`). The context comes from `prebuilt_binary(root, image)`. `done` records `record_prebuilt_digest(root, name, image, &digest)` for `PREBUILT` images.
  - **`stale.rs`.** `const PROXY` becomes `pub const PREBUILT: &[&str] = &["dat/proxy", "dat/mcp"];`.

```rust
fn prebuilt_record(root: &Path, name: &str, image: &str) -> PathBuf {
    root.join("data/workers").join(name).join(format!("{}.digest", image.replace('/', "-")))
}

/// The context digest setup and serve judge worker `name`'s prebuilt `image` by: the root's
/// own binary when there is one, else the digest setup last built that worker's from, else
/// the binary beside this dat.
pub fn prebuilt_digest(root: &Path, name: &str, image: &str) -> Option<String> {
    let ctx = |bin: &Path| super::setup::context_for(root, image, bin).ok().map(|c| c.digest);
    let own = match image {
        "dat/mcp" => root.join("images/mcp/dat-mcp"),
        _ => root.join("images/proxy/dat-proxy"),
    };
    if own.is_file() {
        return ctx(&own);
    }
    let kept = std::fs::read_to_string(prebuilt_record(root, name, image)).ok().map(|s| s.trim().to_string())
        .filter(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()));
    kept.or_else(|| ctx(&super::setup::prebuilt_binary(root, image).ok()?))
}

pub fn record_prebuilt_digest(root: &Path, name: &str, image: &str, digest: &str) {
    let path = prebuilt_record(root, name, image);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir).and_then(|_| std::fs::write(&path, digest));
    }
}
```

  The record file name for `dat/proxy` stays `dat-proxy.digest`, so existing records still count. In `expected`, `PREBUILT.contains(image)` uses `prebuilt_digest`. In `verdict`, the filter becomes `.filter(|i| !PREBUILT.contains(i) || cap.arch == std::env::consts::ARCH)`. `why` keeps its special text for `dat/proxy` and adds `dat/mcp: this laptop's dat-mcp changed`. In `needed`:

```rust
let agents = crate::config::load_agents(root).ok();
let live = agents.as_ref().is_some_and(|a| a.values().any(|a| !a.mcp.is_empty()))
    || match repo {
        Some(r) => p.repos.get(r).is_some_and(|r| !r.mcp.is_empty()),
        None => p.repos.values().any(|r| !r.mcp.is_empty()),
    };
if live {
    out.insert("dat/mcp".into());
}
```

  Reuse `agents` for the existing image set instead of loading twice.
  - **`MANUAL.md` §8, step 3.** The list of built images gains `dat/mcp` (the MCP forwarder for live MCP calls). `dat/mcp`, like `dat/proxy`, is built from this laptop's binary, so only for the same CPU architecture.

- [ ] **Step 4: run.** `cargo test -p dat worker::` and `cargo clippy --workspace`.
- [ ] **Step 5: commit** `feat(worker): setup builds dat/mcp; runs with live MCP need it fresh`.

---

### Task 11: live MCP roles run on workers

**Files:**
- Modify: `crates/dat/src/flow.rs` (`RemoteOp`, `agent_job`, `images_ready`, `host_ready`, `settle_op`, tests), `crates/dat/src/worker/testing.rs` (`ScriptedExecutor`)

**Interfaces:**
- Consumes: Tasks 1–10.
- Produces:
  - `RemoteOp.mcp_grant: Option<String>`: the worker grant id, saved with the op before Start. Never the key.
  - `App::images_ready(&self, w: &str, ctx: &Ctx, extra: &[&str])`: a live-MCP job adds `dat/mcp`.
  - `settle_op` calls `exec.mcp_restore(op, grant)` before `resume_job`.
  - `ScriptedExecutor` runs its job's `mcp_calls` (Task 8's `testing::mcp_calls`) on its own root's forwarder socket, after its script lines, and returns their replies as `mcp_replies`.

- [ ] **Step 1: write the failing tests.** In `flow.rs` tests, a `WorkerRun` helper:

```rust
/// `app()` whose worker connection relays MCP calls to `gw` (a `FakeHttp`), with a fake gateway
/// for job start, and `lead` calling `loki:q` live.
fn app_mcp(&self, gw: &str) -> App {
    use crate::worker::remote::{RemoteExecutor, Timing, Transport};
    let ms = std::time::Duration::from_millis;
    self.mcp_yaml();
    let mut app = self.app();
    let remote = RemoteExecutor::new("w", self.laptop.path(), Transport::Unix(self.socket()), 1).unwrap()
        .with_relay_exe(self.dat.clone()).with_timing(Timing { base: ms(50), max: ms(200), give_up: ms(10_000) }).with_mcp_endpoint(gw);
    app.remotes.lock().unwrap().insert("w".into(), Arc::new(remote));
    app.gateway = Arc::new(crate::worker::testing::FakeGateway::new(json!({})));
    app.agents.get_mut("lead").unwrap().mcp = vec![("loki".into(), "q".into())];
    app
}
```

The tests (replacing `an_mcp_role_is_refused_on_a_worker`):

```rust
fn worker_grants(laptop: &std::path::Path) -> Vec<crate::mcp::WorkerGrant> {
    std::fs::read_dir(laptop.join("data/mcp/worker")).into_iter().flatten().flatten()
        .filter_map(|e| serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok()).collect()
}

#[tokio::test]
async fn a_live_mcp_role_runs_on_a_worker_through_the_laptops_gateway() {
    let w = WorkerRun::new().await;
    let gw = crate::worker::testing::FakeHttp::start(crate::worker::testing::HttpMode::Echo).await;
    let app = w.app_mcp(&gw.url);
    let mut ctx = w.started(&app).await;
    let out = app.agent("W-1", &mut ctx, "lead", json!({"script_lines": 1,
        "mcp_calls": [{"server": "loki", "body": {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "q"}}}]})).await.unwrap();
    assert!(out["mcp_replies"][0]["result"]["echo"].as_u64().is_some_and(|n| n > 0), "{out}");
    let seen = gw.seen();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].headers.iter().any(|(n, v)| n == "authorization" && v.starts_with("Bearer ")));
    assert!(worker_grants(w.laptop.path()).is_empty(), "revoked at the job's end");
    assert_eq!(std::fs::read_dir(w.laptop.path().join("data/mcp/grants")).map_or(0, |d| d.count()), 0);
    assert!(app.load("W-1").unwrap().2.remote_op.is_none());
}

#[tokio::test]
async fn a_laptop_restart_keeps_a_live_mcp_jobs_grant() {
    let w = WorkerRun::new().await;
    let gw = crate::worker::testing::FakeHttp::start(crate::worker::testing::HttpMode::Echo).await;
    let app = w.app_mcp(&gw.url);
    let mut ctx = w.started(&app).await;
    // The call comes well after the restart: the worker's job runs on meanwhile.
    let job = w.crash_mid_job(&app, &mut ctx, json!({"script_lines": 4, "gap_ms": 100,
        "mcp_calls": [{"server": "loki", "after_ms": 1500, "body": {"jsonrpc": "2.0", "id": 2, "method": "tools/call"}}]})).await;
    let r = app.load("W-1").unwrap().2.remote_op.unwrap();
    let grant = r.mcp_grant.clone().expect("recorded before Start");
    let before = crate::mcp::load_worker_grant(w.laptop.path(), &grant).unwrap();
    let ctx_text: String = app.db(|c| Ok(c.query_row("SELECT ctx FROM issues WHERE key = 'W-1'", [], |r| r.get(0))?)).unwrap();
    assert!(!ctx_text.contains(&before.key), "the run's record names the grant, never its key");
    assert!(before.expires.is_some(), "the job had started");
    app.remote("w").unwrap().drop_connection(); // the old serve is gone
    let app2 = w.app_mcp(&gw.url);
    let (state, _, mut ctx) = app2.load("W-1").unwrap();
    app2.settle_remote("W-1", state, &mut ctx).await.unwrap();
    let out = ctx.remote_op.clone().unwrap().outcome.unwrap().output.unwrap();
    assert!(out["mcp_replies"][0]["result"].is_object(), "answered after the restart: {out}");
    let seen = gw.seen();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].headers.iter().any(|(n, v)| n == "authorization" && v == &format!("Bearer {}", before.key)), "the same key");
    assert_eq!(crate::mcp::load_worker_grant(w.laptop.path(), &grant).map(|g| g.expires).ok(), None, "acked: revoked");
    assert_eq!(r.job, job);
}

#[tokio::test]
async fn a_write_whose_reply_is_lost_is_not_resubmitted() {
    let w = WorkerRun::new().await;
    let gw = crate::worker::testing::FakeHttp::start(crate::worker::testing::HttpMode::Hang).await;
    let app = Arc::new(w.app_mcp(&gw.url));
    let mut ctx = w.started(&app).await;
    let a = app.clone();
    let job = tokio::spawn(async move {
        a.agent("W-1", &mut ctx, "lead", json!({"script_lines": 1,
            "mcp_calls": [{"server": "loki", "body": {"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "write_it"}}}]})).await
    });
    for _ in 0..200 {
        if !gw.seen().is_empty() { break; }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(gw.seen().len(), 1, "the write reached the gateway");
    app.remote("w").unwrap().drop_connection(); // its reply can't come back now
    let out = job.await.unwrap().unwrap();
    assert_eq!(out["mcp_replies"][0]["error"]["code"], json!(dat_core::mcp::OUTCOME_UNKNOWN));
    assert!(out["mcp_replies"][0]["error"]["message"].as_str().unwrap().contains("outcome is unknown"));
    assert_eq!(gw.seen().len(), 1, "never resubmitted");
}

#[tokio::test]
async fn a_stopped_mcp_job_loses_its_grant_at_once() {
    let w = WorkerRun::new().await;
    let gw = crate::worker::testing::FakeHttp::start(crate::worker::testing::HttpMode::Echo).await;
    let app = w.app_mcp(&gw.url);
    let mut ctx = w.started(&app).await;
    {
        let mut fut = Box::pin(app.agent("W-1", &mut ctx, "lead", json!({"script_lines": 50, "gap_ms": 100})));
        loop {
            tokio::select! {
                _ = &mut fut => panic!("the job ended before the stop"),
                _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
            }
            let running = app.load("W-1").unwrap().2.remote_op.is_some_and(|r| transcript(w.laptop.path(), &r.job).lines().count() >= 2);
            if running {
                break;
            }
        }
        assert!(!worker_grants(w.laptop.path()).is_empty(), "live while it runs");
        // A stop drops the step's future: `CancelGuard` cancels the op, and with it the grant.
    }
    assert!(worker_grants(w.laptop.path()).is_empty());
    assert_eq!(std::fs::read_dir(w.laptop.path().join("data/mcp/grants")).map_or(0, |d| d.count()), 0);
}

#[tokio::test]
async fn a_live_mcp_job_needs_a_fresh_dat_mcp_on_its_worker() {
    let mut w = WorkerRun::new().await;
    let bin = tempfile::tempdir().unwrap();
    w.reporting_images(bin.path()).await;
    let gw = crate::worker::testing::FakeHttp::start(crate::worker::testing::HttpMode::Echo).await;
    let app = w.app_mcp(&gw.url);
    let mut ctx = w.started(&app).await;
    crate::worker::testing::laptop_with_images(w.laptop.path());
    let mut labels = crate::worker::stale::expected(w.laptop.path(), "w");
    labels.insert("dat/mcp".into(), "0123456789abcdef".into());
    crate::worker::testing::set_labels(bin.path(), &labels);
    tokio::time::sleep(crate::worker::remote::IMAGES_FRESH).await;
    // The run needs no dat/mcp (no agents.yaml, no repo `mcp:`): only the live-MCP job does.
    app.host_ready("W-1", &mut ctx).await.unwrap();
    let e = app.agent_job("W-1", &mut ctx, "lead", json!({}), false).await.unwrap_err();
    assert!(crate::host::wait_cause(&e).is_some_and(|(_, why)|
        why == "images out of date on w (dat/mcp: this laptop's dat-mcp changed) — run `dat worker setup w`"), "{e:#}");
}
```

This mirrors `a_job_checks_its_own_image_too`.

- [ ] **Step 2: run them.** `cargo test -p dat live_mcp laptop_restart_keeps a_write_whose a_stopped_mcp dat_mcp_on_its_worker` fails: Task 1's refusal still stands.

- [ ] **Step 3: `ScriptedExecutor`.** After its script lines, and before the output is returned:

```rust
let replies = crate::worker::testing::mcp_calls(&super::mcp_fwd::socket_path(&self.0.root), &spec).await;
if !replies.is_empty() {
    output["mcp_replies"] = json!(replies);
}
```

(`output` is the `match role { … }` value: bind it `let mut output`.)

- [ ] **Step 4: flow.**
  - **`RemoteOp`.** Add:

```rust
/// The worker grant (`mcp::WorkerGrant`) of a live-MCP job: restored before the op is
/// followed after a restart, revoked with the op (run host spec §6.2). Never the key.
pub mcp_grant: Option<String>,
```

  - **`agent_job`.** Delete the Task 1 refusal. `mcp_prepare` (Task 1) already returns the config it loaded with the tools (`Option<(GatewayConfig, tools)>`, bound as `mcp_prepared`): no second `mcp::load`. In the `JobSpec` literal, replace the `mcp:` match:

```rust
// A worker job's grant is recorded here and lives from the job's start (run host spec §6.2).
mcp: match (&mcp_prepared, remote) {
    (Some((cfg, tools)), true) => Some(crate::mcp::worker_grant(&self.root, cfg, &job_id, &agent, tools)?),
    (Some((_, tools)), false) => Some(crate::mcp::grant_for(&self.root, &job_id, &agent, tools)?),
    (None, _) => None,
},
```

  The `RemoteOp { … }` literal saved before Start gets `mcp_grant: spec.mcp.as_ref().and_then(|m| m.grant.clone())`. The literal sits after `spec` is built, so this reads it. Test literals that list every field (search `RemoteOp { op:`) get `mcp_grant: None`.
  - **The images.** Both `images_ready` calls in `agent_job` pass `&Self::job_images(&agent)`:

```rust
/// The images a job on a worker needs beyond the run's: its own, and dat/mcp for live calls.
fn job_images(agent: &Agent) -> Vec<&str> {
    let mut v = vec![agent.image.as_str()];
    if !agent.mcp.is_empty() {
        v.push("dat/mcp");
    }
    v
}
```

  (an associated fn, called `Self::job_images(&agent)`; it takes no `self`). `images_ready` becomes `async fn images_ready(&self, w: &str, ctx: &Ctx, extra: &[&str])` with `needed.extend(extra.iter().map(|s| s.to_string()))`. `host_ready` passes `&[]`.
  - **`settle_op`.** Before `exec.resume_job(…)`:

```rust
// Its calls are answered again with the same key, expiry and budget. A grant swept meanwhile
// leaves the job's calls refused, and it still finishes.
if let Some(g) = &r.mcp_grant {
    if let Err(e) = exec.mcp_restore(&r.op, g) {
        eprintln!("{key}: MCP grant of op {}: {e:#}", r.op);
    }
}
```

  - Revocation needs no flow code: `forget_op` → `ack`, `drop_stale_op` → `cancel` + `ack`, the lost path of `settle_op` → `ack`, a stopped step → `CancelGuard` → `cancel_or_defer` (Task 9).

- [ ] **Step 5: run.** `cargo test -p dat` (all) and `cargo clippy --workspace`.
- [ ] **Step 6: commit** `feat(flow): roles with live MCP calls run on LAN workers`.

---

### Task 12: `dat worker check` probes MCP through to the laptop

**Files:**
- Modify: `crates/dat/src/worker/daemon.rs` (`mcp_probe` op), `crates/dat/src/worker/mcp_fwd.rs` (`ask`, `probe_container`, `probe_in_process`), `crates/dat/src/worker/remote.rs` (`mcp_probe`), `crates/dat/src/mcp.rs` (`probe_grant`; `worker_grant` on a shared `new_worker_grant`), `crates/dat/src/worker/cli.rs` (`mcp_row` in `check_rows`), `crates/dat/src/worker/testing.rs` (`fwd_call` over `mcp_fwd::ask`; `HttpMode::Tools`)

**Interfaces:**
- Produces:
  - `mcp_fwd::ask(sock: &Path, req: &FwdRequest) -> Result<FwdReply>` (async), a forwarder socket client
  - `mcp_fwd::probe_in_process(root, key, server) -> Result<usize>` and `mcp_fwd::probe_container(docker, endpoint, server, key) -> Result<usize>` (both async)
  - Daemon op `mcp_probe` (args `{"mcp": WorkerMcp, "server": "<name>"}`, result `{"tools": N}`)
  - `RemoteExecutor::mcp_probe(&self, server: &str, m: &runner::McpJob) -> Result<usize>`
  - `mcp::probe_grant(root, cfg, server) -> Result<runner::McpJob>`: role `probe`, job `probe-<8 hex>`, `max_calls` 1, `timeout_secs` 60, live at once
  - `dat worker check`: an `MCP` row when the profile has an MCP server with tools
  - `HttpMode::Tools(usize)`: answers `initialize`, and `tools/list` with that many tools

- [ ] **Step 1: write the failing tests.** In `remote.rs` tests:

```rust
#[tokio::test]
async fn an_mcp_probe_goes_through_the_worker_to_the_laptops_gateway() {
    let (laptop, worker, _d, r, gw) = mcp_pair(crate::worker::testing::HttpMode::Tools(3)).await;
    let cfg: dat_core::mcp::GatewayConfig = serde_yaml::from_str("servers:\n  loki: {url: http://x, tools: {q: {}, l: {}}}").unwrap();
    let m = crate::mcp::probe_grant(laptop.path(), &cfg, "loki").unwrap();
    assert!(crate::mcp::grant_path(laptop.path(), &m.key).exists(), "a probe's grant is live at once");
    assert_eq!(r.mcp_probe("loki", &m).await.unwrap(), 3);
    let methods: Vec<String> = gw.seen().iter().map(|s| serde_json::from_slice::<Value>(&s.body).unwrap()["method"].as_str().unwrap().into()).collect();
    assert_eq!(methods, ["initialize", "tools/list"]);
    assert!(!crate::mcp::grant_path(laptop.path(), &m.key).exists(), "revoked after the probe");
    let _ = worker;
}
```

In `daemon.rs` tests:

```rust
#[tokio::test]
async fn an_mcp_probe_names_no_key_in_its_answer() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    let args = json!({"mcp": {"key": "probekey0123456789ab", "servers": ["loki"]}, "server": "loki"});
    c.send(&start("p1", "mcp_probe", args)).await;
    // Refuse every call: the probe fails, and its error must not quote the key.
    let (_, calls, res) = follow_answering(&mut c, "p1", |call| Some(McpReply::rpc(&call.req, &B64.decode(&call.body).unwrap(), dat_core::mcp::REFUSED, "no"))).await;
    assert_eq!(calls.len(), 1, "initialize, refused");
    let e = res.unwrap_err();
    assert!(!e.contains("probekey0123456789ab") && e.contains("initialize"), "{e}");
}
```

- [ ] **Step 2: run.** `cargo test -p dat mcp_probe` fails to compile.
- [ ] **Step 3: implement.**
  - **`testing.rs`.** `HttpMode::Tools(n)`. In `FakeHttp`'s answer, a request whose `method` is `initialize` gets `{"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "0"}}`, and `tools/list` gets `{"tools": [{"name": "t<i>", "inputSchema": {"type": "object"}}; n]}`. `fwd_call` becomes `mcp_fwd::ask(sock, &req).await.unwrap()`.
  - **`mcp_fwd.rs`.**

```rust
/// One request on the forwarder socket `sock`, as `dat-mcp forward` makes it.
pub async fn ask(sock: &Path, req: &FwdRequest) -> Result<FwdReply> {
    use tokio::io::AsyncWriteExt;
    let (r, mut w) = tokio::net::UnixStream::connect(sock).await?.into_split();
    w.write_all(format!("{}\n", serde_json::to_string(req)?).as_bytes()).await?;
    let mut r = tokio::io::BufReader::new(r);
    match tokio::time::timeout(REPLY_DEADLINE + Duration::from_secs(5), proto::read_line_capped(&mut r, m::FWD_LINE_MAX)).await {
        Ok(Ok(proto::Line::Text(l))) => Ok(serde_json::from_str(&l)?),
        _ => anyhow::bail!("no answer on the forwarder socket"),
    }
}

/// `initialize` then `tools/list` through this daemon's own socket: the probe where no host
/// docker runs a probe container (in-process daemons).
pub async fn probe_in_process(root: &Path, key: &str, server: &str) -> Result<usize> {
    let mut n = 0;
    for (id, method) in [(1, "initialize"), (2, "tools/list")] {
        let body = serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": {}});
        let req = FwdRequest { server: server.into(), headers: vec![("authorization".into(), format!("Bearer {key}")),
            ("content-type".into(), "application/json".into()), ("accept".into(), "application/json, text/event-stream".into())],
            body: B64.encode(body.to_string()) };
        let r = ask(&socket_path(root), &req).await?;
        let v: serde_json::Value = serde_json::from_slice(&B64.decode(&r.body)?)?;
        anyhow::ensure!(v.get("result").is_some(), "{method}: {}", v["error"]["message"].as_str().unwrap_or("no result"));
        n = v["result"]["tools"].as_array().map_or(0, Vec::len);
    }
    Ok(n)
}

/// The probe as an agent makes it: a `dat/mcp probe` container on the job network, its key in
/// its environment only.
pub async fn probe_container(docker: &str, endpoint: &str, server: &str, key: &str) -> Result<usize> {
    let run = tokio::process::Command::new(docker)
        .args(["run", "--rm", "--read-only", "--cap-drop", "ALL", "--security-opt", "no-new-privileges",
            "--network", crate::runner::NETWORK, "-e", "DAT_MCP_KEY", "dat/mcp", "probe", &format!("{endpoint}/{server}")])
        .env("DAT_MCP_KEY", key).kill_on_drop(true).output();
    let out = tokio::time::timeout(Duration::from_secs(90), run).await.map_err(|_| anyhow::anyhow!("the probe took over 90 s"))??;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(|_| anyhow::anyhow!("the probe container printed no answer"))?;
    match v["ok"].as_bool() {
        Some(true) => Ok(v["tools"].as_u64().unwrap_or(0) as usize),
        _ => anyhow::bail!("{}", v["error"].as_str().unwrap_or("the probe failed")),
    }
}
```

  - **The daemon's `run_op`.**

```rust
"mcp_probe" => {
    #[derive(Deserialize)]
    struct ProbeArgs {
        mcp: crate::executor::WorkerMcp,
        server: String,
    }
    // A serde error could quote the key.
    let p: ProbeArgs = serde_json::from_value(a).map_err(|_| anyhow!("bad mcp_probe args"))?;
    super::mcp_fwd::check_worker_mcp(&p.mcp)?;
    ensure!(p.mcp.servers.contains(&p.server), "mcp_probe: {} isn't one of its servers", p.server);
    let endpoint = self.ensure_forwarder().await?;
    let secrets = [p.mcp.key.clone()];
    let _route = self.mcp.add(&p.mcp.key, &id, "probe", &p.mcp.servers, &owner)?;
    let n = match self.host_docker.clone() {
        Some(docker) => super::mcp_fwd::probe_container(&docker, &endpoint, &p.server, &p.mcp.key).await,
        None => super::mcp_fwd::probe_in_process(&self.root, &p.mcp.key, &p.server).await,
    }.map_err(|e| anyhow!(redact_all(&format!("{e:#}"), &secrets)))?;
    json!({"tools": n})
}
```

  - **`mcp.rs`.** Split `worker_grant`'s body into `fn new_worker_grant(root, cfg, job: &str, role: &str, tools, max_calls: u32, timeout_secs: u64) -> Result<McpJob>`. `worker_grant` passes the agent's values to it.

```rust
/// A short grant for `dat worker check`'s probe of `server`: every listed tool, one call, and
/// live at once (the probe starts right away).
pub fn probe_grant(root: &Path, cfg: &GatewayConfig, server: &str) -> Result<crate::runner::McpJob> {
    let Some(sc) = cfg.servers.get(server) else { bail!("unknown MCP server {server}") };
    let tools = [(server.to_string(), sc.tools.keys().cloned().collect::<Vec<_>>())].into();
    let job = format!("probe-{}", &crate::runner::random_key()?[..8]);
    let m = new_worker_grant(root, cfg, &job, "probe", &tools, 1, 60)?;
    activate_worker_grant(root, m.grant.as_deref().expect("a worker grant"), crate::db::now() as u64)?;
    Ok(m)
}
```

  - **`RemoteExecutor`.**

```rust
/// `dat worker check`'s MCP row (run host spec §6.2): a probe on the worker, through its
/// forwarder, this connection and the relay, to this laptop's gateway, under grant `m`.
pub async fn mcp_probe(&self, server: &str, m: &crate::runner::McpJob) -> Result<usize> {
    let grant = m.grant.as_deref().context("a probe needs a worker grant")?;
    let op = runner::random_key()?;
    self.relay.register(&op, grant)?;
    let args = json!({"mcp": crate::executor::WorkerMcp { key: m.key.clone(), servers: m.servers.clone(), endpoint: String::new() },
        "server": server});
    let res = self.call(&op, "mcp_probe", &args, |_, _| Ok(())).await;
    self.relay.revoke(&op);
    Ok(res?["tools"].as_u64().unwrap_or(0) as usize)
}
```

  - **`cli.rs`.** At the end of `check_rows`, when the connection and status rows succeeded:

```rust
if let Some(row) = mcp_row(root, p, name, w, limit).await {
    rows.push(row);
}
```

```rust
/// The `MCP` row: with an MCP server that has tools, a probe of the first one from the worker
/// to this laptop's gateway (starting it, as a job would), within `limit` like the other rows. It
/// opens a second connection to the worker (the probe's own). None without such a server.
async fn mcp_row(root: &Path, p: &Profile, name: &str, w: &Worker, limit: Duration) -> Option<Check> {
    let cfg = crate::mcp::load(root, &p.name).ok()?;
    let server = cfg.servers.iter().find(|(_, s)| !s.tools.is_empty()).map(|(n, _)| n.clone())?;
    let probe = async {
        crate::mcp::ensure_gateway(root, &cfg).await?;
        let m = crate::mcp::probe_grant(root, &cfg, &server)?;
        let r = super::remote::RemoteExecutor::new(name, root, super::remote::Transport::Command(w.transport_argv()), 1)?;
        r.mcp_probe(&server, &m).await
    };
    Some(match tokio::time::timeout(limit, probe).await {
        Ok(Ok(n)) => Check::ok("MCP", format!("{server}: {n} tools, through this laptop's gateway")),
        Ok(Err(e)) => Check::fail("MCP", format!("{server}: {}", clean(&format!("{e:#}")))),
        Err(_) => Check::fail("MCP", format!("{server}: no answer within {} s", limit.as_secs())),
    })
}
```

  The existing `check_rows` tests use a root without `mcp.yaml`, so they get no row and stay unchanged.
- [ ] **Step 4: run.** `cargo test -p dat` and `cargo clippy --workspace`.
- [ ] **Step 5: commit** `feat(worker): dat worker check probes MCP from the worker to the laptop's gateway`.

---

### Task 13: end to end, a live call on a loopback worker; docs

**Files:**
- Modify: `scripts/worker-mcp-loopback-e2e.sh`, `docs/MANUAL.md` (§8, §10), `docs/HOW_IT_WORKS.md` ("LAN workers", "MCP gateway and prefetch")

**Interfaces:**
- Consumes: everything above; Task 2's script (`run_prefetch`, helpers, trap).
- Produces: the script runs `run_prefetch`, then `run_live`. Its PASS line is `PASS: prefetch and a live MCP call ran on the loopback worker`.

- [ ] **Step 1: `run_live`.** After `run_prefetch`, with its serve stopped:

```bash
run_live() {
  KEY=MCPB-$(date +%s)
  sed -i 's/^  refiner: { model: sonnet, prefetch: log_snapshot }$/  refiner: { model: sonnet, mcp: ["loki:loki_label_names"] }/' "$L/config/agents.yaml"
  grep -q 'mcp: \["loki:loki_label_names"\]' "$L/config/agents.yaml" || die "could not give the refiner a live MCP tool"
  cat > "$L/data/local/issues/$KEY.yaml" <<EOF
key: $KEY
summary: List the log labels
description: |
  Repository: calc. Before anything else, call the MCP tool mcp__loki__loki_label_names exactly
  once, and name two of its labels in your summary. Ask no questions.
EOF
  "$DAT" --root "$L" start "$KEY" --on loop
  "$DAT" --root "$L" serve --model haiku > "$L/data/e2e-serve-b.log" 2>&1 &
  SERVE=$!
  # The job's key, read from the laptop's grant record while the job runs (0600, this run's own).
  KEYS=$(mktemp /tmp/dat-mcpw-keys.XXXXXX)
  grab_key() { python3 -I -c 'import json,glob,sys; [print(json.load(open(p))["key"]) for p in glob.glob(sys.argv[1] + "/*.json")]' "$L/data/mcp/worker" >> "$KEYS" 2>/dev/null; [ -s "$KEYS" ]; }
  wait_for "the refiner's grant record" 900 grab_key
  wait_for "the refiner's job of $KEY" 900 refiner_done
  JOB=$(refiner_job)
  python3 -I - "$L/data/mcp/audit/$JOB.jsonl" "$W/data/jobs/$JOB/stream.jsonl" <<'PY' || die "live call checks"
import json, sys
audit, stream = sys.argv[1:]
calls = [json.loads(l) for l in open(audit) if l.strip()]
assert any(c.get("via") == "agent" and c.get("tool") == "loki_label_names" and c.get("status") == "ok" for c in calls), f"audit: {calls}"
assert "mcp__loki__loki_label_names" in open(stream).read(), "the worker's transcript has no call"
PY
  FWD=dat-mcp-fwd-$(cat "$W/data/root-id")
  [ "$(docker inspect -f '{{index .Config.Labels "dat.mcp.mode"}}' "$FWD")" = forward ] || die "no forwarder $FWD"
  [ -z "$(docker port "$FWD")" ] || die "$FWD publishes a port"
  [ "$(docker port dat-mcp 8080/tcp)" = 127.0.0.1:8782 ] || die "the gateway's agent listener isn't on 127.0.0.1:8782 only"
  ! grep -rqF -f "$KEYS" "$W/data" 2>/dev/null || die "an MCP key is on the worker's disk"
  ! grep -rq 'Bearer ' "$W/data" 2>/dev/null || die "an Authorization header is on the worker's disk"
  [ -z "$(ls "$L/data/mcp/worker" 2>/dev/null)" ] || die "the job's grant record outlived it"
  ! grep -rqF -f "$KEYS" "$L/data/mcp/grants" 2>/dev/null || die "the job's grant outlived it"
  "$DAT" --root "$L" stop "$KEY" >/dev/null
  kill "$SERVE"; wait "$SERVE" 2>/dev/null; SERVE=''
  rm -f "$KEYS"
  echo "ok: $KEY's refiner ($JOB) called loki_label_names live from loop"
}
run_live
```

  Move `refiner_job` and `refiner_done` out of `run_prefetch` to the top level, with `$KEY` read when called. Change the PASS line. Add `$KEYS` to the trap's removals, and `docker rm -f "$FWD"` (by `$W`'s root id) to the cleanup. Update the header comment: it now checks a live call too.

- [ ] **Step 2: run it.** `cargo build -q -p dat -p dat-mcp && DAT_WORKER_MCP_E2E=1 scripts/worker-mcp-loopback-e2e.sh`. Expected: two `ok:` lines, then `PASS: …`, exit 0, and the cleanup line reports no leftovers. It costs two Haiku refiner jobs.
- [ ] **Step 3: docs.**
  - **`MANUAL.md` §10.** Replace the "**Workers**" paragraph:

> **Workers**: roles with MCP run on LAN workers too, and the gateway, its grants, tools, credentials, OAuth logins and audit stay on this machine. Prefetch runs here, and its results travel in the job's input. Live calls go from the agent on the worker to a small forwarder there (`dat-mcp-fwd-<id>`, image `dat/mcp`), over the worker's existing ssh connection, to this machine's gateway on `127.0.0.1:8782`. This machine opens no port on your network.
>
> - **Grants:** each job's grant starts counting when the job starts, not while it waits, and ends with it.
> - **Lost connections:** if the connection drops during a call, the agent is told the call's outcome is unknown. dat never repeats an MCP call.
> - **Limits:** at most 4 calls run at once per job.
> - **Setup:** `dat worker setup <name>` builds `dat/mcp` on the worker. `dat worker check <name>` probes MCP from the worker to here.
> - **One machine, two roles:** if this machine is also a worker's Docker (a loopback worker), `dat worker setup` retags `dat/mcp` there, so the local gateway is recreated once no MCP job runs; a source `docker build -t dat/mcp` marks the worker's image stale.
> - **Port 8782:** a gateway started by an older dat lacks this port. It is recreated once no MCP job runs; until then, worker calls fail with "not made".

  - **`MANUAL.md` §8.** Edit the existing sentence in place (it reads "the worker protocol is version 2", under "The laptop and its workers need the same dat version"): change `version 2` to `version 3`. Add no second protocol sentence. Leave "a worker from before version 2 can't take" blobs as it is.
  - **`HOW_IT_WORKS.md`, "LAN workers".** "now 2" becomes "now 3". Add a paragraph:

> **MCP on workers** (run host spec §6): prefetch runs on the laptop and travels in the job input. For live calls the job gets a `WorkerMcp { key, servers, endpoint }` and calls the worker's forwarder (`dat-mcp forward`, container `dat-mcp-fwd-<root id>` on `dat-agents`). The forwarder hands each request to the daemon over `data/worker/mcp/fwd.sock`. The daemon resolves the key to the job's route and sends `mcp_call` on that laptop's connection. The laptop checks it against the op's grant (`data/mcp/worker/<id>.json`; the run records only the id) and posts it to the gateway's agent listener on `127.0.0.1:8782`, and an `mcp_reply` goes back.
>
> - **Not stored:** calls are messages, never op events.
> - **Large bodies:** over 1 MiB they go as blobs.
> - **No retries:** a broken connection gives the agent "outcome unknown", and nothing is retried.
> - **Grants:** live from the worker's `{"mcp": "started"}` event, revoked on ack or cancel, and restored before a resume.

  - **`HOW_IT_WORKS.md`, "MCP gateway and prefetch".** Add one sentence pointing to that paragraph: roles with MCP run on workers too.
- [ ] **Step 4: commit** `test(e2e): a live MCP call on a loopback worker; docs for MCP on workers`.

---

## Spec coverage

| Spec | Task |
|---|---|
| §6 policy stays on the laptop (grants, tool lists, credentials, OAuth, audit) | 3 (`WorkerMcp` holds only key, servers, endpoint), 6, 9 |
| §6.1 refusal lifted for prefetch-only roles; prefetch in the input via §4; no descriptor, grant or forwarder; no Claude model needed | 1, 2 |
| §6.2 route over the RPC: forwarder → socket → daemon → `McpCall` → relay → 8782 | 3, 4, 7, 8, 9 |
| §6.2 request/reply, no streams | 3 (messages), 4 (GET 405) |
| §6.2 gateway port 8782 → 8080 on loopback; 8781 never; `Host: 127.0.0.1` | 5, 9 |
| §6.2 `JobSpec.mcp` laptop-only; `WorkerMcp`; daemon validates; runner builds `DAT_MCP_KEY` and `--mcp-config` | 3, 8 |
| §6.2 key redaction in worker events, results, errors | 8, 12 |
| §6.2 routing: route before the container; key → one route; that connection only; unknown key refused on the worker | 7, 8 |
| §6.2 laptop checks each request against the op's grant; logs IDs only | 9 |
| §6.2 grant recorded before Start; expiry from the job's start; revoked on finish, stop, failed start; restored before `resume_job` | 6, 9, 11 |
| §6.2 no retries or replay; "outcome unknown"; nothing in the op log | 4, 7, 8, 9, 11 |
| §6.2 ≤ 4 in flight per job; bodies over 1 MiB via §4; deadline `timeout_secs` + 30; off the reader task; prompt failure while disconnected | 7, 9 |
| §6.2 forwarder per root, alias on the job network, never `dat-mcp`; mounts only `data/worker/mcp/`; idempotent, labelled, recreated for a new image without breaking live jobs | 8 |
| §6.2 `dat/mcp` in `SETUP_IMAGES` and `context_for`, prebuilt, arch check; forward mode before `State::load` | 4, 10 |
| §6.2 `dat worker check` grant-scoped probe | 12 |
| §6.2 job start re-checks forwarder readiness | 8 (`ensure_forwarder` per MCP job), 11 (`dat/mcp` freshness) |
| §4 protocol bump (laptop and worker together) | 3 |
| §9 unit: `WorkerMcp` redaction; a route refusing an unknown key and a mismatched op | 3, 7, 8, 9 |
| §9 worker: a grant expiring while queued; a laptop restart with a live MCP job; a lost write reply; two laptops on one worker; local dat and a worker on one Docker | 9, 11, 7 (rebind by its own laptop only), 8 (forwarder naming) |
| §9 end to end (loopback) | 2, 13 |

## Open questions / decisions taken

1. **`McpCall` and `McpReply` are messages, not ops** (`{"mcp_call": …}`, `{"mcp_reply": …}`), so the op store never sees them. They carry no HTTP method: the forwarder answers GET and DELETE with 405 itself, as the stateless gateway does.
2. **The worker's daemon sets `WorkerMcp.endpoint`.** The laptop can't know the worker's root id or job network, and a laptop-chosen host would be a way to point agents elsewhere. Whatever the laptop sends there is replaced.
3. **"Grant ID" is a random, non-secret record id** (`g` + 16 hex). The key lives only in the laptop's 0600 record and the grant file. `RemoteOp.mcp_grant` stores the id, and the run's record never holds the key.
4. **The expiry starts at the worker's `{"mcp": "started"}` op event.** It is a lifecycle marker, not MCP traffic, emitted after the worktree turn and every check. The grant file doesn't exist before it (or before the first call, should that come first). A queued job holds no live capability.
5. **A route's connection** is the session that started the op, or the last session of the same laptop (`client`) that followed it. Another laptop's follow never takes it. With none, calls fail at once ("not made").
6. **Revocation happens in `RemoteExecutor::ack` and `cancel`.** It finds records by op, so it works after a restart with nothing in memory. That covers a confirmed finish, a failed start (a verdict, then `ack`), a stop (`CancelGuard`) and a stale op (`drop_stale_op`). A restore that fails (record swept) is logged, and the job's calls are refused.
7. **Bodies over 1 MiB.**
   - **Replies:** they use the existing `blob_put` on the same connection.
   - **Requests:** they are stored on the worker for the laptop (`blobs::store`) and read with `blob_get {"blob": …}`.
   - Both use one connection, one attempt and no retry. `FWD_BODY_MAX` (16 MiB) caps both.
8. **Prefetch-only roles get no grant anywhere**, locally too. The spec says only that they need none on workers, but locally the grant had no tools and served nothing. This also lets Codex models use prefetch (§6.1 "Model").
9. **`dat/mcp` freshness.** `stale::needed` requires it when a role in `agents.yaml` or a repository has `mcp:` entries. Prefetch-only runs don't need it, and a live-MCP job checks it again for itself (`job_images`).
10. **`dat/mcp` is built on workers from this laptop's `dat-mcp` binary**, like `dat/proxy`: the same arch only, with the digest recorded (`data/workers/<name>/dat-mcp.digest`).
11. **The gateway gets a layout label (`dat.mcp.layout=2`)**, so an older gateway without the 8782 port is recreated. Live grants defer that, as an image change does, and worker calls fail with "not made" until then.
12. **The forwarder mounts `data/worker/mcp/` read-only.** Connecting to a unix socket needs no write access to the mount. If a Docker setup proves otherwise in Task 13's e2e, switch to `:rw` (the directory holds only the socket).
13. **The e2e is a new script, `scripts/worker-mcp-loopback-e2e.sh`, in the loopback family**, not more steps in `worker-loopback-e2e.sh`. It needs the Loki fixture and the machine's single `dat-mcp`, which the calcstack e2e should not depend on. It uses the team engine's refiner, the cheapest role whose `agents.yaml` entry can carry `prefetch:` and `mcp:`. *If the user wants it folded into the existing loopback script, its two functions move over unchanged.*
14. **Deadlines.**
    - **Laptop:** waits for the gateway `timeout_secs` + 30 s per server (spec).
    - **Worker:** waits a flat 95 s, above any laptop deadline (`timeout_secs` < 60 is validated).
    - **Forwarder:** waits 120 s.
    - So the side nearer the agent always answers last, with a precise error.
15. **One protocol bump (3) in Task 3.** Tasks 7–12 extend it before any release (`blob_get {"blob"}`, `mcp_probe`). *If a release is cut mid-plan, bump again where the next wire change lands.*
