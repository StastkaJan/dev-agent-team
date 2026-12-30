# Worker relay, Plan R1d: paired workers in the app, and the docs

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Pair and use a relay worker from the desktop app, and document it:
- Settings → Workers: **Add worker** offers *SSH* or *Pair code*; pairing shows the laptop key's fingerprint to read out to the worker's owner;
- paired rows show `paired`, `via: direct|relay`, RTT and the worker's dat version; `root` and endpoints are read-only; **Set up** is disabled with the `dat worker setup --local` hint; **Unpair** and **Update endpoints**;
- the Inbox's `WAITING_HOST` card and escalations show §8's typed reasons; the run detail says `via relay`, and "cancel pending on desk-pc" after a stop during an outage; the Workflows legend names updates;
- `docs/features/workers.md` publishes the supported envelope (§6.2) and the paired-worker steps.

**Architecture:**
- The app never speaks to a worker. It runs the dat CLI through `crates/api` (`Host`), as Settings → Workers does today (`crates/api/src/cli.rs:107-149`). New host methods: `worker_pair` (streams `dat worker add --pair --json`), `worker_pair_cancel`, `worker_update_endpoints`, `worker_unpair` (`dat worker rm`).
- `IssueDetail` (`crates/api/src/db.rs:53-67`) gains two read-only facts from files the laptop already writes: `data/workers/<name>/link.json` (Plan R1c decision 9) and `data/workers/<name>/pending-cancels/<op>` (`worker/remote.rs:682-684`). To name the op after a stop, Flow keeps it in `ctx.stopped_op`.

**Tech Stack:** React 19 + TypeScript (`app/src`), Tauri 2 (`app/src-tauri`), Rust (`crates/api`, a small change in `crates/dat/src/flow.rs`).

**Spec:** `docs/superpowers/specs/2026-11-03-worker-relay-design.md`: §11 (app touchpoints, minus the token-expiry warning and the update state, which need R3 and R2), §6.2 "Supported envelope" (published in `docs/features/workers.md`), §8's laptop texts as the app shows them, §12 acceptance items 1-5 and 8.

**Depends on:** Plans R1a, R1b and R1c (the CLI shapes: `dat worker add --pair --json` lines, `WorkerStatus.via`, `WorkerRow.paired`, the typed error texts).

## Decisions not in the spec

| # | Decision | Why |
|---|---|---|
| 1 | **Unpair** runs `dat worker rm <name>`, not a `workers-save` without the row. | Only `rm` sends the best-effort `unpair` (§5.5, R1c decision 7); the save would leave the laptop's key on the worker. |
| 2 | A running pairing can be cancelled from the dialog (`worker_pair_cancel` kills that `dat` process). Before the owner's `y` a cancel consumes nothing (§5.2). After it, the worker may already have committed: the dialog then says "if desk-pc's owner already confirmed, paste the same code again within 5 minutes to finish" (R1c decision 12's recovery). | A pairing waits up to 5 minutes for the owner's `y`; a dialog the user can't close is worse than a cancel whose one risk has a stated recovery (review I4). |
| 3 | Flow keeps the stopped run's op as `ctx.stopped_op: {op, worker}` in the `DONE` ctx; the run detail shows "cancel pending on <worker>" while that op's pending-cancel file exists. | Today the stop clears `ctx.remote_op` after its ack (`flow.rs:1176-1191`), so nothing else names the op whose cancel waits. |
| 4 | The run detail's `via` is the worker's **last** connection (`link.json`), with its age. | One worker connection serves every run on it (`RemoteExecutor` per worker), so the path belongs to the worker, not to the run. |
| 5 | The token-expiry warning and the worker's update state are not shown in R1. | They come from R3 (tokens) and R2 (`update` in the welcome); R1 has nothing to show. |

## Global Constraints

- **Worker-supplied text is untrusted:** render it only as React text, never as HTML (the rule at the top of `app/src/Workers.tsx:5-7`). A pairing code is passed to dat as one argv element, never through a shell.
- **Values reach dat's argv as data:** options joined with `=` and positionals after `--`, as every `Host` method does (`crates/api/src/cli.rs:69-71`).
- **No new IPC for a worker's state:** status still comes from `dat worker status --json` every 30 s while the tab shows.
- **Checks:** `cargo test -p dat-api`, `cargo check -p dat-app`, `cd app && pnpm check && pnpm build`. For `crates/dat` (Task 1 only), the clippy-diff rule of Plans R1a-R1c (`/tmp/r1d-clippy-base.txt`).
- **Look:** check each UI task with the `dat-ui-screenshot` skill (Vite dev, the mocked Tauri bridge, Playwright), with mocks for a paired row (via relay), an unreachable paired row ("no longer accepts this laptop: pair again"), and a pairing in progress.
- **Commits:** conventional subject; message written to a file with the Write tool and committed with `git commit -F <file>` as its own Bash command (a hook rejects heredocs); check with `git log -1 --oneline`; end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- **No stray processes.** After each task, `pgrep -af 'vite|playwright|dat (worker|serve)'` shows nothing you started.

---

### Task 1: host methods, Tauri commands and the run detail's facts

**Files:**
- Modify: `crates/api/src/cli.rs` (beside `worker_status`/`worker_check`/`worker_setup` :106-149; tests :396-)
- Modify: `crates/api/src/db.rs` (`IssueDetail` :53-67, `issue_detail` :238-300)
- Modify: `app/src-tauri/src/desktop.rs` (commands :56-69, the `generate_handler!` list :213-214)
- Modify: `crates/dat/src/flow.rs` (`Ctx` :94-155 gains `stopped_op`; the stop path :1162-1191; the test `a_stopped_worker_run_acks_its_op` :5380)

**Interfaces:**
- Produces:

  ```rust
  // crates/api/src/cli.rs
  impl Host {
      /// Streams `dat worker add --pair=- --jobs=<n> --json -- <name>`, the code on its stdin
      /// (never in argv: it carries the PSK; R1c decision 13), into `on_event`
      /// (`{"fingerprint", "worker"}` first); returns its `{"done": true, "ok", "error"?}` line.
      pub async fn worker_pair(&self, name: String, code: String, jobs: u32, on_event: impl Fn(Value) + Send + 'static) -> Result<Value, String>;
      /// Kills the running `worker_pair` of `name`, if any.
      pub fn worker_pair_cancel(&self, name: String) -> Result<(), String>;
      /// `dat worker add --update-endpoints=<code> -- <name>`.
      pub async fn worker_update_endpoints(&self, name: String, code: String) -> Result<String, String>;
      /// `dat worker rm -- <name>`: removes the entry, then tells the worker (best effort).
      pub async fn worker_unpair(&self, name: String) -> Result<String, String>;
  }
  /// A worker code as dat takes it: `dat-worker-pair:v1:` and base64, at most 4 KiB, no whitespace inside.
  fn worker_code(code: &str) -> Result<&str, String>;
  // crates/api/src/db.rs
  pub struct IssueDetail {
      // … existing fields …
      /// The run's worker's last connection: `{"via": "direct"|"relay", "at": <unix s>}`.
      pub worker_link: Option<Value>,
      /// The worker whose pending cancel of this run's stopped op hasn't been delivered yet.
      pub cancel_pending: Option<String>,
  }
  // crates/dat/src/flow.rs
  #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
  pub struct StoppedOp { pub op: String, pub worker: String }
  pub struct Ctx { /* … */ #[serde(default, skip_serializing_if = "Option::is_none")] pub stopped_op: Option<StoppedOp> }
  ```

  Tauri commands (`desktop.rs`): `worker_pair(name, code, jobs, on_event: Channel<Value>)`, `worker_pair_cancel(name)`, `worker_update_endpoints(name, code)`, `worker_unpair(name)`.
- Consumes: R1c's CLI (`add --pair --json`, `--update-endpoints`, async `rm`).

- [ ] **Step 1: Write the failing tests.**
  - In `crates/api/src/cli.rs` tests, with the existing `TestHost` and `fake_dat_recording` (:428-466 show the pattern):

    ```rust
    #[tokio::test]
    async fn worker_pairing_commands_reach_dat_as_data() {
        let t = TestHost::new();
        // The fake reads its stdin into `$root/stdin`, so the test sees the code arrive there.
        t.fake_dat_recording(r#"cat > "$root/stdin"; echo '{"fingerprint":"ab12-cd34","worker":"desk-pc"}'; echo '{"done":true,"ok":true}'"#);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let s = seen.clone();
        let code = "dat-worker-pair:v1:eyJ4IjoxfQ==";
        let done = t.host.worker_pair("desk".into(), code.into(), 2, move |e| s.lock().unwrap().push(e)).await.unwrap();
        assert_eq!(done, serde_json::json!({"done": true, "ok": true}));
        assert_eq!(seen.lock().unwrap()[0]["fingerprint"], "ab12-cd34");
        assert_eq!(std::fs::read_to_string(t.dir.path().join("stdin")).unwrap().trim(), code);
        assert_eq!(t.argv(), ["worker", "add", "--pair=-", "--jobs=2", "--json", "--", "desk"], "the code goes on stdin");
        t.host.worker_update_endpoints("desk".into(), code.into()).await.unwrap();
        assert_eq!(t.argv(), ["worker", "add", &format!("--update-endpoints={code}"), "--", "desk"]);
        t.host.worker_unpair("desk".into()).await.unwrap();
        assert_eq!(t.argv(), ["worker", "rm", "--", "desk"]);
        for bad in ["dat-pair:v1:abc", "dat-worker-pair:v1:a b", "", &format!("dat-worker-pair:v1:{}", "A".repeat(5000))] {
            assert!(t.host.worker_pair("desk".into(), bad.into(), 1, |_| {}).await.is_err(), "{bad:?}");
        }
        assert!(t.host.worker_unpair("a b".into()).await.is_err(), "worker names are checked first");
    }
    ```

    `fake_dat_recording(then)` (`crates/api/src/testing.rs:38`) records the argv and then runs `then` as shell; `argv()` (:43) reads the last call's.
  - In `crates/api/src/db.rs` tests (beside the `issue_detail` test :512):

    ```rust
    #[test]
    fn the_run_detail_knows_its_workers_path_and_a_pending_cancel() {
        let t = crate::testing::TestHost::new();
        t.insert_issue("W-1", "DONE", r#"{"worker":"desk","stopped_op":{"op":"op-1","worker":"desk"}}"#);
        let dir = t.dir.path().join("data/workers/desk");
        std::fs::create_dir_all(dir.join("pending-cancels")).unwrap();
        std::fs::write(dir.join("link.json"), r#"{"via":"relay","at":5}"#).unwrap();
        std::fs::write(dir.join("pending-cancels/op-1"), "").unwrap();
        let d = t.host.issue_detail("W-1".into()).unwrap();
        assert_eq!(d.worker_link, Some(serde_json::json!({"via": "relay", "at": 5})));
        assert_eq!(d.cancel_pending.as_deref(), Some("desk"));
        std::fs::remove_file(dir.join("pending-cancels/op-1")).unwrap();
        assert_eq!(t.host.issue_detail("W-1".into()).unwrap().cancel_pending, None, "delivered");
    }
    ```

    `TestHost` has no `insert_issue`: write the row with `t.sql(…)` (`crates/api/src/testing.rs:48`), with the columns the existing `issue_detail` test (:512) inserts.
  - In `crates/dat/src/flow.rs`, extend `a_stopped_worker_run_acks_its_op` (:5380): after the stop, `ctx.stopped_op == Some(StoppedOp { op: "op-s".into(), worker: "w".into() })`.
- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `cargo test -p dat-api`, then `cargo test -p dat --bin dat flow::tests::a_stopped_worker_run_acks_its_op`.
Expected: compile errors naming `worker_pair`, `worker_link` and `stopped_op`.

- [ ] **Step 3: Implement.**
  - **`worker_code`:** trimmed; prefix `dat-worker-pair:v1:`; at most 4096 bytes; the rest `A-Za-z0-9+/=` only.
  - **`worker_pair`:** `worker_name(&name)?` and `worker_code(&code)?`; then `worker_setup`'s body (:119-149) with argv `["worker", "add", "--pair=-", "--jobs=<n>", "--json", "--", name]`, the code and a newline written to the child's stdin (`Stdio::piped()`, then closed), its own `RUNNING` list (one pairing per name), and the child's pid kept in a `static PAIRING: Mutex<HashMap<String, u32>>` until it exits. `jobs` is clamped to 1..=64.
  - **`worker_pair_cancel(name)`:** `kill -TERM <pid>` for the recorded pid of `name` (never a pid not in the map). A cancel before the owner's `y` consumes nothing; after it the worker may have committed, and the dialog shows decision 2's recovery (the same code again within 5 minutes).
  - **`worker_update_endpoints`, `worker_unpair`:** `self.dat(...)` (the plain-text runner the other actions use), returning dat's stdout.
  - **`IssueDetail`:** after reading `ctx` (:299), compute:
    - `worker`: `ctx["worker"]`, else `ctx["remote_op"]["worker"]`;
    - `worker_link`: `data/workers/<worker>/link.json` parsed, `None` when missing or bad. Check the name with `worker_name` before it becomes a path.
    - `cancel_pending`: when `ctx["stopped_op"]` names `{op, worker}` (both checked as names), `Some(worker)` while `data/workers/<worker>/pending-cancels/<op>` exists.
  - **Flow's stop path:** before `ctx.remote_op = None` (:1184), the worker is `r.worker`, else `ctx.worker`, else the run host when it is a worker (`self.run_host(&ctx).worker()`): ops saved before `RemoteOp.worker` existed, or started before placement, have `worker: None` (`flow.rs:1176-1180`; review I5). `ctx.stopped_op = worker.map(|w| StoppedOp { op: r.op.clone(), worker: w })`. A run re-enqueued under the key starts from a fresh ctx, so the field goes with it.
  - **`desktop.rs`:** four commands in the style of `worker_setup` (:64-69); add them to `generate_handler!` (:213-214).
- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat-api`, `cargo test -p dat --bin dat flow`, `cargo check -p dat-app`.
Expected: PASS.

- [ ] **Step 5: Commit**

Commit `feat(api): pair, unpair and update a worker's endpoints from the app`.

---

### Task 2: Settings → Workers: pairing and paired rows (spec §11)

**Files:**
- Modify: `app/src/Workers.tsx`
- Modify: `app/src/workers.ts` (a `transport(w)` helper)
- Modify: `app/src/styles.css` (only if the dialog needs a class the help dialog's `start-dialog` doesn't give)

**Interfaces:**
- Produces, in `workers.ts`:

  ```ts
  /** How a row reaches its worker, for display: "ssh", "command" or "paired". */
  export function transport(w: WorkerRow): "ssh" | "command" | "paired";
  /** The endpoints of a paired row as one line: "relay wss://… · direct 192.168.1.20:7790". */
  export function endpointsText(p: PairedEntry): string;
  ```

- UI: `WorkerStatus` gains `via?: "direct" | "relay"`.
- Consumes: Task 1's commands.

- [ ] **Step 1: Write the failing check** in `app/scripts/workers-check.mjs` (it runs under `pnpm check` against `.check/workers.mjs`):

  ```js
  import { transport, endpointsText } from "../.check/workers.mjs";
  const base = { name: "d", ssh: null, root: "/w", jobs: 1, drain: false, command: null };
  assert.equal(transport({ ...base, ssh: "a@b" }), "ssh");
  assert.equal(transport({ ...base, command: ["dat"] }), "command");
  assert.equal(transport({ ...base, paired: { key: "K", direct: "h:1" } }), "paired");
  assert.equal(endpointsText({ key: "K", relay: "wss://r", room: "AAAAAAAAAAAAAAAAAAAAAA", direct: "h:1" }), "relay wss://r · direct h:1");
  ```

  (merge the import with the file's existing one).
- [ ] **Step 2: Run it and check it fails**

Run: `cd app && pnpm check`
Expected: `transport` is not exported.

- [ ] **Step 3: Implement.**
  - **`workers.ts`:** `transport` and `endpointsText` as specified. The room is never shown: it's in the config file for anyone who needs it.
  - **`Workers.tsx`.**
    - **Add worker** becomes two buttons, `Add SSH worker` (today's `blank()` row) and `Pair a worker…`, which opens a `<dialog>` like the help dialog (:197-217).
    - **The pairing dialog:**
      - fields Name, Jobs (default 3) and a `<textarea>` for the code, checked client-side by its prefix;
      - **Pair** runs `invoke("worker_pair", { name, code, jobs, onEvent })` with a `Channel`;
      - the first event shows, large: "Read this to the worker's owner: <fingerprint>. They confirm it on <worker> with `y`.", plus "Waiting for the owner (up to 5 minutes)…" and a **Cancel** button (`worker_pair_cancel`);
      - the `done` line: `ok` closes the dialog, `load()`s and `refresh()`es, and sets the notice "Paired <name>."; `ok: false` shows its `error` as text and keeps the dialog open;
      - disabled while the form has unsaved edits (`dirty`), with the existing "Save before…" hint: the pairing saves through dat, which checks the file's revision.
    - **Paired rows** (`transport(r) === "paired"`):
      - the SSH column shows `paired` and, in muted text, `endpointsText(r.paired)`;
      - the Root input is read-only (`readOnly`, with a title "from the pairing; display only");
      - Name and Jobs stay editable; a save keeps `paired` as loaded (the row object carries it through `edit`).
    - **`StatusCell`:** `Reachable · via relay · 41 ms · dat 0.1.0-alpha.6` when `s.via` is set. An unreachable paired row shows `s.error` as today (it is the typed §8 text, which names its fix).
    - **Actions on a paired row:**
      - **Test connection** as today;
      - **Set up** disabled, with a `title` and an info line under the row: "Set it up on that machine: `dat worker setup --local`";
      - **Drain/Undrain** as today;
      - **Update endpoints…** opens a small dialog with a code field and runs `worker_update_endpoints`, then `load()`;
      - **Unpair** replaces **Remove**: a `confirm()` naming the worker, then `worker_unpair`, then `load()`. dat's refusals (runs use it, pending cleanups) show in the error line;
      - both are disabled while the form has unsaved edits (`dirty`), with the existing "Save before…" hint: their `load()` would drop those edits (review M14).
    - **The help dialog** (:197-217) gains a section "Pair a PC that you can't reach over SSH": on the PC, `dat worker connector relay init <relay url>`, `dat worker connector --systemd`, `loginctl enable-linger`, then `dat worker pair`. Here, **Pair a worker…**, paste the code, read the fingerprint to the PC's owner. Point to `docs/features/workers.md`.
- [ ] **Step 4: Check it**

Run: `cd app && pnpm check && pnpm build`. Then screenshot Settings → Workers with the `dat-ui-screenshot` skill, mocking `settings_action` (a paired row and an SSH row), `worker_status` (one `via: "relay"`, one unreachable with "desk-pc no longer accepts this laptop: pair again") and `worker_pair` (a fingerprint event, then nothing). Look at: the paired row, the pairing dialog while waiting, and the disabled Set up's hint.

- [ ] **Step 5: Commit**

Commit `feat(app): pair workers and show paired rows in Settings → Workers`.

---

### Task 3: Inbox, run detail and the Workflows legend (spec §11)

**Files:**
- Modify: `app/src/IssueDetail.tsx` (the Machine fact :104)
- Modify: `app/src/App.tsx` (the `host_wait` card :202-204; the escalation card's reason :200)
- Modify: `app/src/Workflows.tsx` (the legend :111-116)
- Modify: `app/src/types.ts` (the `Detail`/`IssueDetail` type: `worker_link`, `cancel_pending`)
- Create: `app/src/reasons.ts`, `app/scripts/reasons-check.mjs`
- Modify: `app/package.json` (`check` :13: bundle and run the new script, as it does for `workers.ts`)

**Interfaces:**
- Produces, in `app/src/reasons.ts`:

  ```ts
  /** A reason split on backticks: commands become `code` parts, everything else stays text. */
  export function codeSpans(reason: string): { text: string; code: boolean }[];
  /** "via relay (3 min ago)" from `worker_link` and now (unix seconds); "" without a link. */
  export function viaText(link: { via?: string; at?: number } | null | undefined, now: number): string;
  ```

- Consumes: Task 1's `worker_link` and `cancel_pending`.

- [ ] **Step 0: Write the failing check**, `app/scripts/reasons-check.mjs`:

  ```js
  import assert from "node:assert/strict";
  import { codeSpans, viaText } from "../.check/reasons.mjs";
  assert.deepEqual(codeSpans("desk-pc no longer accepts this laptop: pair again"), [{ text: "desk-pc no longer accepts this laptop: pair again", code: false }]);
  assert.deepEqual(codeSpans("its owner runs `dat worker setup --local` there"),
    [{ text: "its owner runs ", code: false }, { text: "dat worker setup --local", code: true }, { text: " there", code: false }]);
  assert.deepEqual(codeSpans("an odd ` stays text"), [{ text: "an odd ` stays text", code: false }], "an unpaired backtick is no command");
  assert.equal(viaText({ via: "relay", at: 1000 }, 1180), "via relay (3 min ago)");
  assert.equal(viaText({ via: "direct", at: 1000 }, 1010), "via direct (just now)");
  assert.equal(viaText(null, 0), "");
  console.log("reasons ok");
  ```

  Run `cd app && pnpm check`: it fails, `reasons.mjs` doesn't exist. Then write `reasons.ts` until it passes.
- [ ] **Step 1: Implement.**
  - **Run detail, Machine:** `worker desk-pc · via relay (3 min ago)` from `d.worker_link`. When `d.cancel_pending` is set: a warning line "Stopped here; cancel pending on <worker>: it goes out when <worker> is reachable again" (spec §8's "Lost cancel reply" row).
  - **Inbox `host_wait` card:** the waiting line becomes "Waiting N min for <host>: <reason>; resumes <state>.", with `b.reason` as text. The `<pre>` with the reason (:200) stays for escalations.
  - **Escalation reasons with a command:** in the card's reason, a backticked command (`` `dat worker pair` ``, `` `dat worker setup --local` ``) renders as `<code>`: map `codeSpans(b.reason)` to text and `<code>` elements, never through `dangerouslySetInnerHTML`. The run detail's via line uses `viaText`.
  - **Workflows legend:** "or <b>WAITING_HOST</b> (its worker isn't answering or is updating)".
- [ ] **Step 2: Check it**

Run: `cd app && pnpm check && pnpm build`. Screenshot an issue detail with `worker_link` `{via: "relay"}` and `cancel_pending: "desk-pc"`, an Inbox with a `host_wait` card whose reason is "desk-pc is updating dat to 0.1.0-alpha.7, waiting for 1 job", and an escalation whose reason is "desk-pc no longer accepts this laptop: pair again" (with a backticked command in another).

- [ ] **Step 3: Commit**

Commit `feat(app): typed worker reasons in the Inbox, via and pending cancels in the run detail`.

---

### Task 4: the docs, and the acceptance run (spec §6.2, §12)

**Files:**
- Modify: `docs/features/workers.md`
- Modify: `docs/MANUAL.md` (chapter 8, LAN workers)
- Modify: `docs/relay.md` (the worker connector as a room owner)

**Interfaces:** none.

- [ ] **Step 1: Write the docs.**
  - **`docs/features/workers.md`.** A section "Paired workers (no SSH)" with a flow chart in the file's existing style (§ "Flow charts"):
    - on the worker: `relay init`, `connector --systemd`, linger, `pair`, the owner's `y`;
    - on the laptop: `dat worker add --pair` (or the app), then use.

    Then **"Supported envelope"**, spec §6.2 verbatim in substance:
    - 1 Mbit/s each way and 300 ms RTT at the floor;
    - first code sync up to about 500 MiB of pack at 5 Mbit/s or more inside the 30 min fetch limit;
    - blobs up to 256 MiB with size-scaled deadlines;
    - 2 GiB per tunnel;
    - `stack.history_depth` as the knob for a first sync on a slow link;
    - anything beyond fails explicitly.

    Then a table of what the laptop shows and what to do: §8's non-update rows with their texts.
  - **`docs/MANUAL.md`.** In chapter 8, the worker-side commands of spec §10.3 that exist after R1:
    - `connector serve|--systemd|relay init|relay show|rekey`;
    - `pair [--replace] [--endpoints] [--direct]`;
    - `controllers [rm --keep-ops]`.

    The laptop-side ones: `add --pair`, `add --update-endpoints`, `rm`. Also the `paired:` YAML of §10.1, marked "written by pairing; don't edit by hand", and the worker's `connector.listen` of §10.2.
  - **`docs/relay.md`.** Under the owner/dialer terms R0 introduced: a worker connector owns a room on `/v1/room`, laptops dial `/v1/dial/<room>`; `dat worker connector relay init` prints the `--allow-room` line; a worker's room secret is never `dat remote`'s (they would replace each other, 4409).
  - State the R1 limits plainly: self-update and `setup --local` arrive with R2 (and ship in the same release), hosted relays and tokens with R3.
- [ ] **Step 2: The acceptance run (manual, real network: spec §12 acceptance 1-5 and 8).** On a worker behind NAT with no inbound ports, and a self-hosted `dat-relay` behind TLS:
  1. On the worker:
     - `loginctl enable-linger`;
     - `connector.listen` set to its LAN address;
     - its images built once (R1c decision 10);
     - `dat worker connector relay init wss://<relay>`, and the printed room allowed on the relay;
     - `dat worker connector --systemd` (linger reported on);
     - `dat worker pair`.
  2. On a laptop on another network: Settings → Workers → **Pair a worker…**; read the fingerprint; the owner answers `y`. The row shows `via relay`.
  3. A full atlas issue run reaches `PR_DRAFT` on that worker, and a PR review run posts its drafts. A capture on the relay host shows only TLS; its log shows room events and byte counts only.
  4. On the same LAN as the worker, the next connection shows `via direct`.
  5. Rebooting the worker brings it back without a login (linger), and a run resumes or redoes from its checkpoint.
  6. **Throttled link at the spec's full sizes:** run R1c Task 7's ignored test `throttled_transfers_at_the_spec_floor` (`cargo test -p dat --bin dat worker::paired::tests::throttled -- --ignored --test-threads=1`, about an hour, run alone). It shapes both directions in-process at 1 Mbit/s and 300 ms, with the release scaling rate, and covers the 200 MiB blob up and down, the 8 MiB `files:` shipment and the five uploads competing for four slots. (A netem qdisc would shape egress only, and no real agent job moves 200 MiB.)
  7. (Acceptance 8.) A LAN SSH worker and a phone over `dat remote` on the same relay still pass their tests: `scripts/worker-loopback-e2e.sh` and `cargo test -p dat-remote --all-features --test relay`.

  Record what you saw (commands, outputs, screenshots) in the PR body. Acceptance 6 (an update while a job runs) and 7 (a revoked token) are R2's and R3's.
- [ ] **Step 3: Final check**
  - `cargo test -p dat-api`, `cargo check -p dat-app`, `cd app && pnpm check && pnpm build`.
  - `pgrep -af 'vite|playwright|dat (worker|serve|relay)'` shows nothing you started.
- [ ] **Step 4: Commit**

Commit `docs(workers): paired workers, the supported envelope and the relay's worker rooms`.

## Execution order and parallelism

- Task 1 first (the commands and fields Tasks 2-3 call).
- Tasks 2 and 3 touch different files (`Workers.tsx`/`workers.ts` vs `IssueDetail.tsx`/`App.tsx`/`Workflows.tsx`) and may run in parallel after Task 1.
- Task 4's docs may be written in parallel with Tasks 2-3; its acceptance run comes last, after R1a-R1c and Tasks 1-3 are merged.
