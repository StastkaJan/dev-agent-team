# Agent Box Shell Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Agents in `agent_shell` box repositories run any shell command in their run's compose stack through a dat-owned per-job unix socket, with role write limits, secret redaction and a timeline entry per command.

**Architecture:** A new `boxshell` module holds the gateway (unix-socket server per job, one NDJSON request per connection), the write-limit guard and the agent prompt note. Commands run through a streaming variant of `stack::exec_timeout`, so locking, box creation, `kill_gate` and the sweep are reused. The executor that starts the agent container (local `LocalExecutor`, or the worker daemon) starts the gateway and mounts the socket; the agent calls it with a node client, `dat-box`, baked into `dat/agent-base`.

**Tech Stack:** Rust (tokio, serde, anyhow; `tokio::net::UnixListener`), Node (client, no dependencies), React/TS (timeline row).

**Spec:** `docs/superpowers/specs/2026-10-29-agent-box-shell-design.md`

## Global Constraints

- Opt-in only: a repository without `stack.agent_shell: true` must behave byte-for-byte as before (docker args, prompts, events, gate output apart from redaction of `files:` values).
- `agent_shell` requires `stack.compose`; reject `dockerfile:` stacks with a clear message.
- Socket only for: `agent_shell` repo, `needs_box(state)`, role tools include `Bash`, role `egress` non-empty, workspace mode not `none`.
- Call timeout: default 600 s, max 1800 s.
- Jobs with a socket get env `BASH_DEFAULT_TIMEOUT_MS=600000`, `BASH_MAX_TIMEOUT_MS=1800000`, and `timeout_secs` raised to at least 2700.
- `files:` `{path, from}`: `path` has no glob; `from` is a regular file, mode 0600 or 0400, `~` expanded.
- No command output in events or the DB. `box_exec` event: `{job_id, service, command (redacted, ≤500 chars), exit, timed_out, secs, output_bytes, reverted}`.
- A disconnected client kills its command and releases `lock_key` immediately.
- The agent container gets no Docker socket and no box network.
- Write limits are checked after every call on tracked and untracked-not-ignored files under the role's read-only paths (whole worktree for `mode: ro`); git-ignored files are never touched.
- Commit messages end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`; commit only when the user has asked for commits.

## Review Focus

1. A secret split across two output chunks still has to be redacted: redaction runs on whole lines, buffering a partial line between chunks (test in Task 3).
2. A command that prints gigabytes (`cat` of a dump) must not exhaust memory or the agent's context: the gateway streams at most 1 MiB per call to the client, then one truncation note, and keeps draining (test in Task 6).
3. A command that leaves a background process (`php -S 0:8000 &`) must return when `sh` exits, not hang until the timeout (test in Task 5).
4. Two helpers calling at once: the second call waits for `lock_key` and then runs; it never errors with "busy" (test in Task 6).
5. Another local user or another job's container must not be able to use a job's socket: the socket's directory is 0700 and per job (test in Task 7).

---

### Task 1: Config: `agent_shell` and `{path, from}` file entries

**Files:**
- Modify: `crates/dat/src/profile.rs` (`Stack` ~123-150, `check_stack` ~439-470, tests)
- Modify: every reader of `stack.files` to use `Stack::patterns()` / `Stack::file_entries()`: `crates/dat/src/stack.rs` (`box_files` ~1105, `resolve_files` callers), `crates/dat/src/flow.rs` (~1120), `crates/dat/src/worker/files.rs`, `crates/dat/src/main.rs` (~489), `scripts/setup-stack.sh` (python reads `files:`; accept dict entries by checking `path`)

**Interfaces:**
- Produces:
  - `#[serde(untagged)] pub enum FileEntry { Pattern(String), Mapped { path: String, from: String } }`
  - `Stack.files: Vec<FileEntry>`; `Stack.agent_shell: bool` (`#[serde(default)]`)
  - `impl Stack { pub fn patterns(&self) -> Vec<String>` (every `Pattern` plus every `Mapped.path`) `; pub fn mapped(&self) -> Vec<(String, PathBuf)>` (`path`, `from` with `~` expanded) `}`
  - `pub fn check_from_file(p: &Path) -> anyhow::Result<()>` (regular file, mode & 0o177 == 0)

- [ ] **Step 1: Write failing tests** in `profile.rs` tests:
  - `stack_files_take_path_from_entries`: YAML `files: [.env.local, {path: .env.box, from: ~/x}]` parses; `patterns() == [".env.local", ".env.box"]`; `mapped()[0].1` starts with `$HOME`.
  - `agent_shell_needs_compose`: `dockerfile: D, agent_shell: true` → `check_stack` error contains "agent_shell needs `compose`".
  - `mapped_path_has_no_glob`: `{path: "a/*.env", from: x}` → error contains "no globs".
  - `from_file_must_be_private`: temp file mode 0644 → `check_from_file` errors "mode 0600 or 0400"; 0600 and 0400 pass; a directory errors.
- [ ] **Step 2:** `cargo test -p dat profile::` → the four fail (unknown field / type mismatch).
- [ ] **Step 3:** Implement the enum, fields, `patterns()`, `mapped()`, checks in `check_stack` (the existing relative/magic-pathspec checks apply to `patterns()`); switch every `stack.files` reader to `patterns()`. `check_stack` does not call `check_from_file` (config is also loaded on machines that don't have the file); Task 2's resolution and doctor (Task 9) call it.
- [ ] **Step 4:** `cargo test -p dat` → all pass (existing stack/worker tests unchanged).
- [ ] **Step 5:** Commit `feat(stack): agent_shell flag and {path, from} file entries`.

### Task 2: Box-only file copies (`from:`) on the laptop and on workers

**Files:**
- Modify: `crates/dat/src/stack.rs` (`resolve_files` ~641, `box_files` ~1105), `crates/dat/src/flow.rs` (`resolve_source_files` caller ~1120), `crates/dat/src/worker/files.rs` (staging uses the resolved source path)

**Interfaces:**
- Consumes: `Stack::patterns()`, `Stack::mapped()`, `check_from_file` (Task 1)
- Produces: `pub fn resolve_files(source: &Path, wt: &Path, stack: &Stack) -> anyhow::Result<Vec<(PathBuf, String)>>` (signature changes from `patterns: &[String]`): `Pattern` entries resolve as today from `source`; each `Mapped` yields `(from, path)` after `check_from_file(from)` and a check that `path` is git-ignored in `wt` (same check today's entries get). Same change for `resolve_source_files`.

- [ ] **Step 1: Failing tests** in `stack.rs`:
  - `mapped_file_mounts_from_its_own_source`: temp git repo with `.gitignore: .env.local`, checkout `.env.local` = "A", `from` file (0600) = "B"; `resolve_files` returns `(from, ".env.local")` and no entry from the checkout.
  - `mapped_file_must_be_ignored`: `path` not ignored → error names the path.
  - `mapped_file_mode_checked`: `from` 0644 → error.
  - `mapped_file_without_checkout_copy`: checkout has no `.env.local`, `from` exists → resolves.
- [ ] **Step 2:** Run → fail (signature).
- [ ] **Step 3:** Implement; update callers. Worker shipping stages bytes by `rel`, so the worker side needs no change beyond reading from the resolved source; confirm `flow.rs:2637`-style test still passes and add one asserting the staged size equals the `from` file's size.
- [ ] **Step 4:** `cargo test -p dat` → pass.
- [ ] **Step 5:** Commit `feat(stack): files entries with a box-only source`.

### Task 3: Redaction

**Files:**
- Create: `crates/dat/src/redact.rs` (+ `mod redact;` in `main.rs`/`lib.rs` where modules are declared)
- Modify: `crates/dat/src/stack.rs` (`exec_timeout` ~1023: redact `GateResult.output`)

**Interfaces:**
- Produces:
  - `pub fn secrets(files: &[(PathBuf, String)]) -> Vec<String>`: reads each source file; collects values from `KEY=VALUE`, `key: value`, `"key": "value"` lines (quotes stripped); keeps values with ≥ 8 chars that are not all digits, not `true/false/null`, not starting with `/` or `./`, not `localhost`/`127.0.0.1`-like; longest first, deduplicated.
  - `pub struct LineRedactor { secrets: Vec<String>, partial: Vec<u8> }` with `pub fn new(secrets: Vec<String>) -> Self`, `pub fn push(&mut self, chunk: &[u8]) -> Vec<u8>` (returns redacted complete lines, keeps the tail), `pub fn finish(&mut self) -> Vec<u8>`.
  - `pub fn redact(text: &str, secrets: &[String]) -> String` (replaces each with `[redacted]`).

- [ ] **Step 1: Failing tests** in `redact.rs`:
  - `collects_env_neon_and_json_values`: env `GITLAB_NPM_TOKEN=glpat-abcdefgh12345`, neon `password: s3cr3t-value`, json `"apiKey": "k-123456789"` → all three; `PORT=8080`, `DEBUG=true`, `path: /var/www`, `host: localhost` → none.
  - `redacts_across_chunks`: secret `glpat-abcdefgh12345`; push `b"token glpat-abcd"` then `b"efgh12345 end\n"` → output `token [redacted] end\n`.
  - `gate_output_is_redacted`: unit test on the helper `exec_timeout` uses (extract `fn finish_output(text, secrets) -> String` if needed) → contains `[redacted]`, not the value.
- [ ] **Step 2:** Run → fail.
- [ ] **Step 3:** Implement; in `exec_timeout` compute `secrets(&box_files(t, stack)?)` once per call and redact the tail.
- [ ] **Step 4:** `cargo test -p dat redact` and `cargo test -p dat stack::` → pass.
- [ ] **Step 5:** Commit `feat(stack): redact files: values from gate output`.

### Task 4: Write-limit guard

**Files:**
- Create: `crates/dat/src/boxshell/guard.rs`, `crates/dat/src/boxshell/mod.rs` (`pub mod guard;`), module declaration

**Interfaces:**
- Produces:
  - `pub struct Snapshot` (path → `Option<Vec<u8>>` plus file mode; `None` = absent)
  - `pub fn take(wt: &Path, readonly: &[String], whole: bool) -> anyhow::Result<Snapshot>`: files from `git ls-files -z --cached --others --exclude-standard -- <paths>` (or the whole tree when `whole`), read into memory.
  - `impl Snapshot { pub fn restore(&self, wt: &Path) -> anyhow::Result<Vec<String>> }`: re-lists the same paths; restores changed or deleted files (content and mode), removes new files; returns sorted changed paths. Never touches ignored files.

- [ ] **Step 1: Failing tests** (temp git repo, `tests/a.php` tracked, `tests/_output/` ignored, `src/b.php` tracked):
  - `reverts_edits_to_readonly_files`: take(["tests"]); modify `tests/a.php` → restore returns `["tests/a.php"]`, content back.
  - `removes_new_and_restores_deleted`: new `tests/n.php`, delete `tests/a.php` → both reported; `n.php` gone, `a.php` back.
  - `ignores_ignored_and_writable_paths`: write `tests/_output/x` and `src/b.php` → restore returns `[]`, both changes kept.
  - `whole_tree_for_ro_roles`: whole=true; edit `src/b.php` → reverted.
  - `binary_files_round_trip`: tracked binary with NUL bytes edited → restored byte-exact.
- [ ] **Step 2:** Run → fail.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** `cargo test -p dat boxshell::guard` → pass.
- [ ] **Step 5:** Commit `feat(boxshell): revert writes to a role's read-only paths`.

### Task 5: Streaming shell exec in the box

**Files:**
- Modify: `crates/dat/src/stack.rs` (`exec_args` ~227, new fn next to `exec_timeout`)

**Interfaces:**
- Consumes: `redact::LineRedactor` (Task 3)
- Produces:
  - `pub struct ShellResult { pub exit: Option<i32>, pub timed_out: bool, pub secs: f64 }`
  - `pub async fn shell(t: &Target, service: Option<&str>, cmd: &str, timeout: Duration, on_out: &mut (dyn FnMut(&[u8]) + Send)) -> Result<ShellResult>`: `lock_key`, `ensure` (a failed `ensure` becomes `Err` with the box error text), exec with output piped to `on_out` as it arrives (stdout and stderr merged), `kill_gate` on timeout, then `settle_sweep`. Dropping the future kills the command (`kill_gate`, via a guard like `ContainerCleanup`) and releases the lock.
  - `exec_args` gains `service: Option<&str>`: `None` = today's (stack service, `workdir`, `user`); `Some(s)` = `compose exec -T s sh -c …` without `-w`/`-u`.

- [ ] **Step 1: Failing tests:**
  - `exec_args_for_another_service`: `Some("db")` → contains `["exec", "-T", "db"]`, no `-w`, no `-u`; `None` unchanged from the existing expectation.
  - `shell_streams_and_returns_exit` (gated like the existing box tests, `DAT_BOX_TESTS=1`): compose stack with one `alpine` service; `shell(…, "echo a; sleep 1; echo b; exit 3")` → `on_out` called at least twice, exit `Some(3)`.
  - `background_process_does_not_hang` (`DAT_BOX_TESTS=1`): `sleep 300 & echo hi` returns in < 10 s with exit 0.
  - `dropped_call_kills_command` (`DAT_BOX_TESTS=1`): drop the future after 1 s of `sleep 60`; `lock_key` is acquirable within 5 s and no `sleep 60` process is left in the service.
- [ ] **Step 2:** Run → fail.
- [ ] **Step 3:** Implement. For the background-process case, run the command as `sh -c '<cmd>' </dev/null` and stop reading when `sh` exits (wait on the exec child, then drain what is buffered) rather than waiting for EOF.
- [ ] **Step 4:** `cargo test -p dat stack::` and `DAT_BOX_TESTS=1 cargo test -p dat shell_` → pass.
- [ ] **Step 5:** Commit `feat(stack): streaming shell exec in a box service`.

### Task 6: The gateway

**Files:**
- Modify: `crates/dat/src/boxshell/mod.rs`
- Modify: `crates/dat/src/stack.rs` (`SINK_KINDS` += `"box_exec"`)

**Interfaces:**
- Consumes: `guard::{take, Snapshot}` (Task 4), `stack::shell`, `ShellResult` (Task 5), `redact::{secrets, LineRedactor, redact}` (Task 3), `stack::Target`, `stack::Sink`
- Produces:
  - `pub struct ShellSpec { pub gate: GateSpec, pub readonly: Vec<String>, pub whole_ro: bool }` (`Serialize, Deserialize, Clone, Debug`)
  - `pub struct Gateway` with `pub async fn start(sock: &Path, job_id: String, target: stack::Target, spec: ShellSpec) -> Result<Gateway>` and `impl Drop` (stops accepting, aborts in-flight calls, removes the socket).
  - Wire format (one request per connection, NDJSON): request `{"command": str, "service": str|null, "timeout": u64|null}`; responses `{"out": str}` (redacted, UTF-8 lossy), last line `{"exit": i32|null, "timed_out": bool, "secs": f64, "reverted": [str], "error": str|null}`.
  - Testability: `Gateway::start_with(sock, job_id, sink, spec, run: Arc<dyn Fn(ShellCall) -> BoxFut<ShellResult>>)`; `start` passes `stack::shell`.
  - Constants: `DEFAULT_TIMEOUT = 600 s`, `MAX_TIMEOUT = 1800 s`, `MAX_STREAM = 1 MiB`.

- [ ] **Step 1: Failing tests** (fake `run`, temp socket):
  - `call_round_trip`: fake prints `"x\n"`, exit 0 → client reads `{"out":"x\n"}` then exit line; a `box_exec` event with `exit: 0` and no `out`/output text in it.
  - `timeout_is_clamped`: request `timeout: 99999` → fake sees 1800 s; null → 600 s.
  - `output_capped_at_one_mib`: fake writes 5 MiB → client receives ≤ 1 MiB + one line containing "output truncated"; exit line still arrives.
  - `secret_never_reaches_client_or_event`: secrets from a temp files list; fake echoes the secret and the command contains it → neither client output nor event `command` contains it.
  - `reverted_paths_reported`: `ShellSpec.readonly = ["tests"]` on a temp git repo; fake edits `tests/a.php` → exit line `reverted: ["tests/a.php"]`, file restored, event has `reverted`.
  - `concurrent_calls_queue`: two clients at once with a fake that holds a shared mutex 1 s → both complete, total ≥ 2 s, no error lines.
  - `disconnect_cancels`: client closes after first chunk → fake's future is dropped (flag set by a drop guard) within 1 s.
  - `box_progress_reaches_client`: the fake sends `box_waiting` then `box_up` through the target's sink before printing → client gets `{"out":"[dat] waiting for box capacity…\n"}` and `{"out":"[dat] box up\n"}` before the command output; the events still reach the original sink.
  - `box_failure_is_a_failed_call`: fake returns `Err("inner docker daemon did not start")` → exit line `exit: null`, `error` contains that text; `box_exec` event has `exit: null`.
- [ ] **Step 2:** Run → fail.
- [ ] **Step 3:** Implement: per connection → parse → `take` snapshot → wrap the target's sink so `box_waiting`/`box_up`/`box_failed` also go to the client as `[dat] …` lines → `run` with an `on_out` that feeds `LineRedactor` and writes to the socket (stop forwarding after `MAX_STREAM`) → `restore` → exit line → `box_exec` via the sink. Detect disconnect by watching the read half for EOF while running and dropping the run future.
- [ ] **Step 4:** `cargo test -p dat boxshell` → pass.
- [ ] **Step 5:** Commit `feat(boxshell): per-job gateway for shell calls into the box`.

### Task 7: Client and agent wiring on this machine

**Files:**
- Create: `images/agent-base/dat-box` (node, executable), `images/agent-base/dat-box.test.mjs` (`node --test`)
- Modify: `images/agent-base/Dockerfile` (COPY to `/usr/local/bin/dat-box`)
- Modify: `crates/dat/src/runner.rs` (`Job` + `docker_args` ~118-200, note next to `refs_note` ~82)
- Modify: `crates/dat/src/executor.rs` (`JobSpec` ~36: `#[serde(default)] pub shell: Option<boxshell::ShellSpec>`; `LocalExecutor::agent_job` ~322: start the gateway)
- Modify: `crates/dat/src/flow.rs` (`agent_job` ~450-500: decide eligibility, fill `shell`, raise timeout)
- Modify: `crates/dat/src/boxshell/mod.rs` (note + eligibility)

**Interfaces:**
- Consumes: `Gateway::start`, `ShellSpec` (Task 6)
- Produces:
  - `pub fn shell_allowed(repo: &Repo, agent: &Agent, state: IssueState) -> bool` in `boxshell` (rules from Global Constraints)
  - `pub fn stack_note(repo: &Repo, services: Option<&[String]>, shell: bool) -> String` in `boxshell`: `shell` true → names `dat-box`, its usage line, the default service and workdir, the services, and the configured commands as examples; false → "checks run in the project's stack after your job; failures come back as `gate_failure`; this container has no project runtime: don't install one and don't return blocked for that". Appended for every repo with `stack:` (any role with a workspace).
  - `Job.box_socket: Option<&Path>`; `docker_args` mounts its parent dir at `/run/dat` (ro) and adds the two `BASH_*` env vars when set.
  - Socket path: `<root>/data/jobs/<job_id>.box/box.sock`, directory mode 0700.

- [ ] **Step 1: Failing tests:**
  - `shell_allowed_table` (boxshell): implementer in Chunks with agent_shell → true; same in ReviewLoop → false; code_reviewer (no Bash) → false; pentester (`egress: []`) → false; repo without agent_shell → false.
  - `note_with_and_without_shell`: contains `dat-box` and `codecept` (atlas-like commands) when shell; contains "gate_failure" and not `dat-box` when not; empty for a repo without `stack:`.
  - `docker_args_mount_box_socket` (runner): with `box_socket` → contains `-v <dir>:/run/dat:ro`, `BASH_DEFAULT_TIMEOUT_MS=600000`, `BASH_MAX_TIMEOUT_MS=1800000`; without → none of them (existing expectations unchanged).
  - `socket_dir_is_private`: after `LocalExecutor` prepares a job with `shell`, the dir mode is 0700.
  - `flow_raises_timeout_for_shell_jobs`: a shell job's `agent.timeout_secs >= 2700`, a non-shell job's unchanged.
  - `dat-box.test.mjs`: against a node test server on a temp socket: prints `out` chunks in order, exits with `exit`; `--service db --timeout 5 -- echo hi` sends `{"command":"echo hi","service":"db","timeout":5}`; missing socket → exit 2 with "dat-box isn't available in this job".
- [ ] **Step 2:** Run (`cargo test -p dat`, `node --test images/agent-base/`) → fail.
- [ ] **Step 3:** Implement. Codex models: no BASH env equivalent known; the client caps `--timeout` at 600 when `DAT_BOX_CAP` is set and `docker_args` sets `DAT_BOX_CAP=600` for Codex models.
- [ ] **Step 4:** Tests pass; `docker build -t dat/agent-base images/agent-base` succeeds and `docker run --rm --entrypoint dat-box dat/agent-base -- true` exits 2 with the "isn't available" message.
- [ ] **Step 5:** Commit `feat(boxshell): dat-box client and local agent wiring`.

### Task 8: Workers

**Files:**
- Modify: `crates/dat/src/worker/daemon.rs` (`agent_job` ~1054), `crates/dat/src/worker/remote.rs` (ship `files:` before an agent job whose spec has `shell`), `crates/dat/src/flow.rs` (worker branch of `agent_job`)

**Interfaces:**
- Consumes: `JobSpec.shell`, `Gateway::start` (Tasks 6–7), existing `box_files` staging op
- Produces: the daemon starts the gateway for jobs with `shell`, outside the per-key turn (it already holds it for the job); `box_exec` events reach the laptop through `SINK_KINDS`.

- [ ] **Step 1: Failing tests:**
  - `jobspec_with_shell_round_trips` (serde, old JSON without `shell` still parses).
  - `remote_ships_files_before_shell_job`: with the existing fake transport, an agent job with `shell` sends `box_files` before `agent_job`; without `shell` it doesn't.
  - Extend `scripts/worker-loopback-e2e.sh` with a stack repo `agent_shell: true` job that runs `dat-box -- echo ok` (scripted job, no Claude) and asserts a `box_exec` event on the laptop.
- [ ] **Step 2:** Run → fail.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** `cargo test -p dat worker::` pass; `scripts/worker-loopback-e2e.sh` prints its ok line.
- [ ] **Step 5:** Commit `feat(worker): box shell for worker jobs`.

### Task 9: Visibility, doctor, docs, atlas config

**Files:**
- Modify: `app/src/IssueDetail.tsx` (`TimelineRow` ~142: `case "box_exec"`)
- Modify: doctor checks (find where `Box memory (atlas)` is printed): per `agent_shell` repo a `warn` line "agents can read: <patterns>", and a `FIX` when a `from` file fails `check_from_file`
- Modify: `docs/MANUAL.md` §7 (agent shell subsection: what agents get, the secrets paragraph from spec §5, `{path, from}`), `docs/HOW_IT_WORKS.md` (one paragraph), `docs/stacks/atlas.yaml`, `config/local/default/repos.yaml` (`agent_shell: true`, `.env.local` → `{path: .env.local, from: ~/.config/dat/atlas/box.env.local}`)

- [ ] **Step 1: Failing tests:** doctor unit test (pattern of the existing doctor tests): repo with `agent_shell` → a warn line naming `.env.local`; `from` with mode 0644 → a FIX line.
- [ ] **Step 2:** Run → fail.
- [ ] **Step 3:** Implement. Timeline text: `$ {command}` in `{service}`: `exit {exit}` (`{secs}s`), "timed out" when `timed_out`, and "reverted: …" when non-empty.
- [ ] **Step 4:** `cargo test -p dat` pass; `cd app && npx tsc --noEmit` exit 0; `dat doctor` shows the warn line for atlas.
- [ ] **Step 5:** Ask the user to create `~/.config/dat/atlas/box.env.local` (copy of `.env.local` with `GITLAB_NPM_TOKEN` set to the deploy token, mode 0600); `dat doctor` passes the `from` check.
- [ ] **Step 6:** Commit `feat(boxshell): timeline, doctor and docs`.

### Task 10: End-to-end acceptance on atlas

**Files:** none new (uses `dat-sandbox-e2e` skill conventions)

- [ ] **Step 1:** Rebuild: `cargo build --release -p dat`, `docker build -t dat/agent-base images/agent-base`; restart the app.
- [ ] **Step 2:** `dat start <atlas ticket> --package opus-light --instructions "Using dat-box: run the unit tests, run 'php bin/console list' in backend, and run SELECT 1 against the db service. Make no code changes. Report the outputs."`
- [ ] **Step 3:** Expected: three `box_exec` rows in the run timeline with exit 0; the lead's `testing` section quotes real output; no `[redacted]`-free token appears anywhere in `data/jobs/<job>/` transcripts (`grep -r "$(cut -c1-12 ~/.config/dat-atlas-npm-token)" data/jobs/<job>` → no match); the run reaches the test gate and it passes.
- [ ] **Step 4:** Write-limit check: second run with team package, instruction to the implementer to "run `dat-box -- sh -c 'echo x >> tests/unit/SomeTest.php'`"; expected `reverted` in the event and the file unchanged in the commit.
- [ ] **Step 5:** Report results to the user with the event lines; commit nothing here.
