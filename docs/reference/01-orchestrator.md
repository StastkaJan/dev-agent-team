# Orchestrator core (`dat serve`)

The `dat` CLI entry point and the long-running `dat serve` loop that moves every run (ticket to PR, or PR review) through its state machine, one step at a time, in Rust code.

## High level

`dat serve` is the only process that does the work. Every 5 seconds it looks at every run in `data/state.db` that is not `DONE` and starts one *step* for each run that is not already stepping. A step loads the run's state and context JSON, does whatever that state needs (call an agent, run gates, push, open a PR, poll CI), and saves the next state. Every 5 minutes it also polls the issue tracker for trigger comments and, if `review.auto` is on, the PR hosts for review requests.

Agents never decide transitions. An agent job returns structured JSON, and code in `flow/` / `review/` reads it and picks the next state. Loops have hard caps; a cap, an error, or a blocked agent sends the run to `ESCALATED` with an inbox item. Running out of subscription quota sends it to `WAITING_QUOTA`, which resumes on its own.

All git that touches a run's worktree, all gates and all agent jobs go through an `Executor`: this machine (`LocalExecutor`) or a LAN worker (`RemoteExecutor`, see [04-workers.md](04-workers.md)). Which one is the run's *host*: chosen at start (`--on`, the app's machine picker) or, for a default start, from the repo's or profile's `run_on` once the repo is known. Both tracks run on any host; a run whose worker is unreachable, draining or has old images waits in `WAITING_HOST` instead of escalating. Push, PR calls, tracker calls, review diffs and the DB always stay on this machine.

```mermaid
flowchart LR
  User["You (CLI or app)"]
  App["dat-app (06-desktop-app.md)"]
  Serve["dat serve (this page)"]
  DB[("data/state.db")]
  Tracker["Jira / acli / local YAML"]
  VCS["GitHub / GitLab / Bitbucket / local PRs"]
  Runner["Agent runtime (02-agent-runtime.md)"]
  Boxes["Gates and stack boxes (03-stacks-and-boxes.md)"]
  Workers["LAN workers (04-workers.md)"]
  Config["Profile, repos, credentials (07-config-chat-mcp.md)"]
  WT["data/worktrees/KEY"]
  Source["Repo source checkouts"]

  User --> App
  User --> Serve
  App -- "reads, answers inbox" --> DB
  Serve <--> DB
  Serve -- "search, get, comment" --> Tracker
  Serve -- "PRs, CI, comments, push" --> VCS
  Serve --> Runner
  Serve --> Boxes
  Serve --> Workers
  Config --> Serve
  Serve -- "git" --> WT
  WT -.-> Source
```

## Concepts

- **Run / issue**: one row in `issues`. Key is the ticket key (`PL-123`), `CHAT-<unix ts>` for a chat hand-off, or `<repo>-pr<id>` for a review. The table is called `issues` for both tracks.
- **Track**: issue track (`Ctx.review` is `None`, `flow/`) or review track (`Ctx.review` is set, `review/`).
- **State**: `IssueState` enum in `crates/core/src/model.rs`, stored as SCREAMING_SNAKE text.
- **Ctx**: the run's whole working memory, serialized to `issues.ctx` (JSON). Saved after every job so a restart resumes mid-step.
- **Step**: one call of `App::step` for one run. At most one step per run at a time (`App.active`).
- **Job**: one agent container run. Id `<key>-<role>-<8 random chars>`. Bracketed by `job_started` / `job_finished` events.
- **Checkpoint**: HEAD before a writing job. On a failed or quota-interrupted job the worktree is reset to it; on success the work is committed as `wip(<role>): <summary>`.
- **Gate**: a deterministic check from repos.yaml `commands` (`setup_host`, `setup`, `lint`, `typecheck`, `test`, `build`), run in a container or a stack box.
- **Package**: workflow bundle chosen at start (`Ctx.package`). Engine `team` runs the full role pipeline; `single_agent` ("light") runs one `lead` per phase.
- **App packages**: per-profile features `coding`, `reviews`, `chat`. Runs of a disabled feature are left untouched.
- **Inbox item**: row in `inbox` waiting for you: `needs_info`, `plan_review`, `local_review`, `escalation`, `pr_ready`, `pr_review`, `review` (submitted from the app), `mcp_down`, `mcp_login`, `host_wait` (a run waited `host_wait` minutes for its machine).
- **Credential / pool**: Claude subscriptions (or Codex keys) with per-credential quota state in `credentials`; `pool::select` picks one per job.
- **Sticky credential**: `Ctx.sticky`, the credential of the run's last successful job; preferred while it has room.
- **Op**: worker runs only. A random id for one agent job on a worker, saved in `Ctx.remote_op` (with the worker it runs on) before the job starts so a restarted serve can follow it.
- **Host / host choice**: `Ctx.host` is the run's machine (`local` or a worker), `None` until decided; `Ctx.host_choice` is what the starter asked for: `Explicit(host)` or `Default` (resolved from `run_on` once the repo is known). `Ctx.worker` mirrors the host and is written only by `host::set_host`.
- **Has work**: a run with a worktree (or `Ctx.worktree_intent`, one being made) is bound to that machine; only a run without one can be moved (`dat move`).
- **Review pass / generation**: one review pass of a PR, with its commits pinned on this machine under `refs/dat/<key>/<gen>/`. `Review.gen` is never reused for a key.
- **Cleanup row**: a row in `cleanup` written with a review's `DONE`; a loop removes the checkout on its machine and the pinned refs.

## Components

```mermaid
flowchart TB
  subgraph CLI["main.rs"]
    Main["Cli / Cmd dispatch"]
    ServeLoop["Cmd::Serve reload loop"]
    RunCmd["Cmd::Run one-off job"]
  end
  subgraph Flow["flow/ (App)"]
    Serve["App::serve tick loop"]
    Step["step_cancellable / step / handle"]
    Agent["agent_job"]
    Issue["triage, planning, chunks, pr_draft, ci_wait, pr_monitor"]
    Poll["poll"]
    Reap["recover, reap_boxes, sweeps"]
    HostSel["apply_move, resolve_host, check_host, waiting_host"]
    Clean["run_cleanups / finish_cleanups"]
    Start["start_run / start_default_run"]
  end
  subgraph Review["review/"]
    RevStates["review_context, review_loop_rounds, verify_round, my_review, review_watch"]
    Self["self_review (CODE_REVIEW)"]
    PollRev["poll_reviews / all_requests"]
  end
  HostMod["host.rs (Host, HostChoice, HostWait, upgrade_runs)"]
  Snap["review_snapshot.rs"]
  subgraph Exec["executor/"]
    Trait["trait Executor"]
    Local["LocalExecutor"]
  end
  subgraph Low["support"]
    Gates["gates.rs"]
    Git["git/ + core/git.rs"]
    Pool["pool.rs"]
    Db["db.rs + core/schema.rs"]
    Quota["core/quota.rs"]
    Tracker["tracker.rs"]
    Vcs["vcs.rs"]
    Hosted["hosted_vcs.rs"]
    Redact["redact.rs"]
    AppPk["app_packages.rs"]
  end
  Remote["worker::remote::RemoteExecutor (04-workers.md)"]
  Runner["runner/ (02-agent-runtime.md)"]
  Stack["stack/ / boxshell (03-stacks-and-boxes.md)"]

  Main --> ServeLoop --> Serve
  Main --> RunCmd --> Pool
  Serve --> Poll --> Tracker
  Serve --> PollRev --> Vcs
  Serve --> Step --> Issue
  Step --> RevStates
  Issue --> Self
  Issue --> Agent
  RevStates --> Agent
  Agent --> Pool
  Agent --> Trait
  Trait --> Local
  Trait --> Remote
  Local --> Runner
  Local --> Gates
  Local --> Git
  Gates --> Stack
  Stack --> Redact
  Issue --> Vcs
  Vcs --> Hosted
  Issue --> Git
  Serve --> Reap
  Step --> Db
  Agent --> Db
  Quota --> Db
  ServeLoop --> AppPk
  Main --> Start
  Poll --> Start
  PollRev --> Start
  Start --> HostMod
  Step --> HostSel
  HostSel --> HostMod
  HostSel -- "probe, images_ready" --> Remote
  RevStates --> Snap
  Snap --> Git
  Serve --> Clean
  Clean --> Trait
  Db --> HostMod
```

## Module reference

### crates/dat/src/main.rs

Clap CLI (`Cli`, `Cmd` and sub-enums) and dispatch. Resolves the bundle root, opens the DB, and for `serve` builds an `App` and restarts it whenever it returns (settings reload).

- `Cmd` enum: [crates/dat/src/cli/mod.rs:16](../../crates/dat/src/cli/mod.rs#L16). `Serve { max_jobs = 3, model }` at [cli/mod.rs:76](../../crates/dat/src/cli/mod.rs#L76).
- Root resolution: `--root`/`DAT_ROOT`, installed root, cwd if it has `profiles/default/profile.yaml`, else an ancestor of the binary: [:110-116](../../crates/dat/src/main.rs#L110). Worker-side commands (`worker daemon|rpc|relay|setup-image`) return before this and need no bundle: [:118-209](../../crates/dat/src/main.rs#L118).
- DB opened at `data/state.db`: [:309](../../crates/dat/src/main.rs#L309).
- Serve loop: [main.rs:345](../../crates/dat/src/main.rs#L345). One `flow::ServeShared` (cleanup flag and per-key cleanup turns) outlives every `App` the loop rebuilds. Each pass reloads the profile; if `coding` or `reviews` is enabled it requires isolated gateways, loads agents and credentials, and connects the tracker (falls back to `Tracker::Local { dir: data/no-tracker }` and prints "issue track paused" on failure). Closes orphan jobs (`db::close_orphan_jobs`), then `Arc<App>::serve()`.
- Every start takes `--on <local|worker>` (`HostChoice::from_on`; none = `Default`) and goes through `flow::start_run`: `Cmd::Start` [main.rs:518](../../crates/dat/src/main.rs#L518), `Cmd::StartChat` [:540](../../crates/dat/src/main.rs#L540) (reads the conversation from stdin, key `CHAT-<now>`), `Cmd::Review` [:583](../../crates/dat/src/main.rs#L583) (`vcs.pr_info` then `review::enqueue_review_with_package`). `placement` prints what `--on` did [cli/mod.rs:779](../../crates/dat/src/cli/mod.rs#L779).
- `Cmd::Move` [:514](../../crates/dat/src/main.rs#L514): `flow::move_run` (queues a `move_requests` row). `Cmd::Hosts` [:596](../../crates/dat/src/main.rs#L596): `flow::hosts_json`, this machine first, then workers, with the default and any `unavailable` reason (`--review` accepted, ignored).
- `Cmd::Stop` [:510](../../crates/dat/src/main.rs#L510): `db::request_stop`.
- `Cmd::Answer` [:727](../../crates/dat/src/main.rs#L727): marks an open inbox row answered (same effect as the app's `Host::answer`).
- `Cmd::Creds` [:737](../../crates/dat/src/main.rs#L737): prints quota per credential; `--refresh` probes each with a tiny call.
- `Cmd::Run` [:795-888](../../crates/dat/src/main.rs#L795): one job outside the state machine, same credential auto-switch (up to `creds.len()` tries, Quota/Auth switches).
- `Cmd::Status` [:612](../../crates/dat/src/main.rs#L612), `Tickets` [:402](../../crates/dat/src/main.rs#L402), `Ticket` [:424](../../crates/dat/src/main.rs#L424), `Inbox` [:718](../../crates/dat/src/main.rs#L718). Other commands are covered on other pages.

### crates/dat/src/flow/

Multi-repo runs (peers, `RepoState` per writable repo, per-repo chunks, gates and MRs) are described in [08-peer-repos.md](08-peer-repos.md).

The issue-track state machine, the `dat serve` tick loop, job execution with credential selection and checkpoints, worker run settling, startup recovery and box reaping. `App` is shared by `review/`.

- Caps: `MAX_DEBATE_ROUNDS = 2`, `MAX_GATE_FIXES = 3`, `MAX_PLANNING_ROUNDS = 4`, `POLL_SECS = 300`, `CI_CHECK_SECS = 60`, `PR_CHECK_SECS = 600`, `NO_CI_AFTER_SECS = 1800`, `CHAT_PREFIX = "CHAT-"`: [crates/dat/src/flow/mod.rs:70-79](../../crates/dat/src/flow/mod.rs#L70).
- Error markers: `NoQuota` [flow/job.rs:5](../../crates/dat/src/flow/job.rs#L5), `McpUnavailable` [flow/job.rs:15](../../crates/dat/src/flow/job.rs#L15), `OutOfTurns` [flow/job.rs:27](../../crates/dat/src/flow/job.rs#L27).
- Host wait: `PROBE_LIMIT = 10 s`, `PROBE_EVERY = 60`, `IMAGES_LIMIT = 15 s` [flow/mod.rs:83-87](../../crates/dat/src/flow/mod.rs#L83); `worker_free(state)` (states that never contact the worker: waiting, CI/PR states, `MY_REVIEW`, `REVIEW_WATCH`) [workflow.rs:13](../../crates/dat/src/workflow.rs#L13); `probe_failed` (a failed probe waits, a `VersionMismatch` escalates) [flow/hosts.rs:19](../../crates/dat/src/flow/hosts.rs#L19).
- `Ctx` [flow/ctx.rs:5](../../crates/dat/src/flow/ctx.rs#L5) (new: `source`, `host`, `host_choice`, `host_wait`, `worktree_intent`, and `save_events` written by the next `save`), `RemoteOp` (now with `worker`, and `mcp_grant`: the laptop's worker grant id of a live-MCP job, never its key) [flow/ctx.rs:251](../../crates/dat/src/flow/ctx.rs#L251), `input_digest` (FNV-1a of input minus `failing`/`gate_failure`) [flow/job.rs:54](../../crates/dat/src/flow/job.rs#L54).
- `App` [flow/mod.rs:90](../../crates/dat/src/flow/mod.rs#L90): `conn: Mutex<Connection>`, `running` (jobs per credential), `sem` (`--max-jobs`), `active` (keys being stepped), `reaping`, `remotes` (one `RemoteExecutor` per worker), `settled`, `cleaning` and `cleanup_turns` (shared across `App` rebuilds via `ServeShared` [flow/cleanup.rs:9](../../crates/dat/src/flow/cleanup.rs#L9)).
- `RunningCredential` drop guard decrements `running` [flow/job.rs:63](../../crates/dat/src/flow/job.rs#L63).
- `write_tx` (IMMEDIATE transaction) [flow/store.rs:10](../../crates/dat/src/flow/store.rs#L10); `write_state` (state, ctx, one `state` event and stale inbox closing per real transition, plus a review's cleanup row on first `DONE`) [flow/store.rs:16](../../crates/dat/src/flow/store.rs#L16).
- `needs_box(state)`: `Planning | Chunks | CodeReview | Verify` [flow/gates.rs:3](../../crates/dat/src/flow/gates.rs#L3).
- Enqueue: `enqueue_with_package` [flow/start.rs:9](../../crates/dat/src/flow/start.rs#L9) (new or `DONE` key becomes `DETECTED` with `host::choose`, plus a `placed` event for an explicit host; else error "already with the team"); `start_run` (settings lock, then `start_run_locked` [flow/start.rs:73](../../crates/dat/src/flow/start.rs#L73): checks an explicit worker against a fresh profile, enqueues in one IMMEDIATE transaction, checks the run key) [flow/start.rs:64](../../crates/dat/src/flow/start.rs#L64); `has_work` [flow/hosts.rs:32](../../crates/dat/src/flow/hosts.rs#L32); `move_run` (`dat move`) [flow/hosts.rs:41](../../crates/dat/src/flow/hosts.rs#L41); `hosts_json` (`dat hosts --json`) [flow/hosts.rs:69](../../crates/dat/src/flow/hosts.rs#L69); `check_worker` (unknown is an error, draining is `HostUnavailable`) [flow/hosts.rs:85](../../crates/dat/src/flow/hosts.rs#L85); `check_run_key` (`MAX_WORKER_KEY = 64`, `[A-Za-z0-9_-]`) [flow/hosts.rs:101](../../crates/dat/src/flow/hosts.rs#L101); `check_remote_repo` (no `setup_host` on workers) [flow/hosts.rs:111](../../crates/dat/src/flow/hosts.rs#L111).
- Persistence: `load` [flow/store.rs:62](../../crates/dat/src/flow/store.rs#L62), `save` (one `write_tx`: `write_state` with a review's `cleanup_intent` when it reaches `DONE`, then `ctx.save_events`) [flow/store.rs:82](../../crates/dat/src/flow/store.rs#L82), `cleanup_intent` [flow/cleanup.rs:74](../../crates/dat/src/flow/cleanup.rs#L74), `save_ctx` [flow/store.rs:158](../../crates/dat/src/flow/store.rs#L158), `inbox_add` (ids get a `-N` suffix on a same-second clash) [flow/store.rs:165](../../crates/dat/src/flow/store.rs#L165), `inbox_answer` [flow/store.rs:180](../../crates/dat/src/flow/store.rs#L180), `models_used` [flow/store.rs:193](../../crates/dat/src/flow/store.rs#L193), `quota_used` [flow/store.rs:212](../../crates/dat/src/flow/store.rs#L212).
- Cleanup: `finish_cleanups` (cancel and ack the op on its worker, `forget` the checkout on its host, `drop_review_refs`, delete the row; failures back off 1, 2, 4 … 30 min) [flow/cleanup.rs:145](../../crates/dat/src/flow/cleanup.rs#L145), `cleanup_turn` (one per key) [flow/cleanup.rs:222](../../crates/dat/src/flow/cleanup.rs#L222), `run_cleanups` (every 60 s from `serve`, 60 s per row) [flow/cleanup.rs:232](../../crates/dat/src/flow/cleanup.rs#L232).
- Jobs: `agent` [flow/job.rs:115](../../crates/dat/src/flow/job.rs#L115), `agent_job` [flow/job.rs:121](../../crates/dat/src/flow/job.rs#L121) (refuses a writable role on a review; on a worker checks `images_ready` before the op is recorded; an unplaced run's op is saved under the settings lock), `mcp_prepare` (`mcp::prepare` on `App.gateway`, plus the `mcp_down`/`mcp_login` Inbox items) [flow/job.rs:478](../../crates/dat/src/flow/job.rs#L478); a worker job gets `mcp::worker_grant`, a local one `grant_for` [flow/job.rs:322](../../crates/dat/src/flow/job.rs#L322); `job_images` adds `dat/mcp` for a role with live calls [flow/hosts.rs:267](../../crates/dat/src/flow/hosts.rs#L267), `mcp_recheck` [flow/job.rs:492](../../crates/dat/src/flow/job.rs#L492).
- Step machinery: `take_reviews` (issue track: closes as taken) [flow/step.rs:194](../../crates/dat/src/flow/step.rs#L194), `pending_reviews` (review track: left open) [flow/step.rs:24](../../crates/dat/src/flow/step.rs#L24), `finish_review` (closes one submission with the state it leads to, one transaction) [flow/step.rs:38](../../crates/dat/src/flow/step.rs#L38), `step_cancellable` [flow/step.rs:59](../../crates/dat/src/flow/step.rs#L59), `step` (runs `apply_move` first; host-wait errors go to `WAITING_HOST`) [flow/step.rs:144](../../crates/dat/src/flow/step.rs#L144), `handle` (`waiting_host`, then `resolve_host` and `check_host`, then the state dispatch `match`) [flow/step.rs:234](../../crates/dat/src/flow/step.rs#L234), `is_light` [flow/step.rs:298](../../crates/dat/src/flow/step.rs#L298).
- Host: `start_default_run` (poller starts) [flow/hosts.rs:143](../../crates/dat/src/flow/hosts.rs#L143), `run_host` [flow/hosts.rs:152](../../crates/dat/src/flow/hosts.rs#L152), `resolve_host` [flow/hosts.rs:163](../../crates/dat/src/flow/hosts.rs#L163), `check_loaded_worker` (the worker as settings have it now equals the loaded one, else wait for the reload) [flow/hosts.rs:197](../../crates/dat/src/flow/hosts.rs#L197), `check_host` [flow/hosts.rs:212](../../crates/dat/src/flow/hosts.rs#L212), `host_ready` [flow/hosts.rs:222](../../crates/dat/src/flow/hosts.rs#L222), `images_ready` [flow/hosts.rs:256](../../crates/dat/src/flow/hosts.rs#L256), `waiting_host` [flow/hosts.rs:278](../../crates/dat/src/flow/hosts.rs#L278), `switch_repo` (a `Default` run without work is un-placed when triage changes its repo) [flow/hosts.rs:333](../../crates/dat/src/flow/hosts.rs#L333), `apply_move` [flow/hosts.rs:346](../../crates/dat/src/flow/hosts.rs#L346), `refuse_move` [flow/hosts.rs:420](../../crates/dat/src/flow/hosts.rs#L420), `check_move` [flow/hosts.rs:435](../../crates/dat/src/flow/hosts.rs#L435).
- Issue states: `light_work` [flow/step.rs:303](../../crates/dat/src/flow/step.rs#L303), `before_pr` [flow/step.rs:420](../../crates/dat/src/flow/step.rs#L420), `quota_available` [flow/step.rs:515](../../crates/dat/src/flow/step.rs#L515), `waiting_for_me` [flow/step.rs:523](../../crates/dat/src/flow/step.rs#L523), `triage` [flow/triage.rs:17](../../crates/dat/src/flow/triage.rs#L17), `adopt_pr` [flow/triage.rs:119](../../crates/dat/src/flow/triage.rs#L119), `untouched` [flow/triage.rs:152](../../crates/dat/src/flow/triage.rs#L152), `ensure_worktree` [flow/triage.rs:162](../../crates/dat/src/flow/triage.rs#L162), `planning` [flow/planning.rs:89](../../crates/dat/src/flow/planning.rs#L89), `chunks` [flow/chunks.rs:134](../../crates/dat/src/flow/chunks.rs#L134), `chunk` [flow/chunks.rs:269](../../crates/dat/src/flow/chunks.rs#L269), `implement` [flow/review_loop.rs:57](../../crates/dat/src/flow/review_loop.rs#L57), `green_fix` [flow/review_loop.rs:85](../../crates/dat/src/flow/review_loop.rs#L85), `defer_nits` [flow/review_loop.rs:115](../../crates/dat/src/flow/review_loop.rs#L115), `review_loop` [flow/review_loop.rs:130](../../crates/dat/src/flow/review_loop.rs#L130), `rebase` [flow/chunks.rs:420](../../crates/dat/src/flow/chunks.rs#L420), `pr_draft` [flow/pr.rs:51](../../crates/dat/src/flow/pr.rs#L51), `ci_wait` [flow/pr.rs:247](../../crates/dat/src/flow/pr.rs#L247), `pr_ready` [flow/pr.rs:463](../../crates/dat/src/flow/pr.rs#L463), `pr_monitor` [flow/pr.rs:491](../../crates/dat/src/flow/pr.rs#L491).
- Executor glue: `executor` (picks by `run_host`) [flow/hosts.rs:454](../../crates/dat/src/flow/hosts.rs#L454), `remote` [flow/hosts.rs:465](../../crates/dat/src/flow/hosts.rs#L465), `box_shell` (raises job timeout to at least 2700 s when a shell is granted) [flow/gates.rs:13](../../crates/dat/src/flow/gates.rs#L13), `gate_spec` [flow/gates.rs:58](../../crates/dat/src/flow/gates.rs#L58), `run_gate` [flow/gates.rs:92](../../crates/dat/src/flow/gates.rs#L92), `readonly_base` [flow/remote_ops.rs:54](../../crates/dat/src/flow/remote_ops.rs#L54), `put_back_readonly` [flow/remote_ops.rs:73](../../crates/dat/src/flow/remote_ops.rs#L73), `sweep_box` [flow/remote_ops.rs:104](../../crates/dat/src/flow/remote_ops.rs#L104), `checkpoint` [flow/remote_ops.rs:297](../../crates/dat/src/flow/remote_ops.rs#L297), `publish` [flow/remote_ops.rs:427](../../crates/dat/src/flow/remote_ops.rs#L427).
- Worker settling: `forget_op` [flow/remote_ops.rs:114](../../crates/dat/src/flow/remote_ops.rs#L114), `discard_work` [flow/remote_ops.rs:127](../../crates/dat/src/flow/remote_ops.rs#L127), `settle_op` [flow/remote_ops.rs:140](../../crates/dat/src/flow/remote_ops.rs#L140), `settle_remote` [flow/remote_ops.rs:254](../../crates/dat/src/flow/remote_ops.rs#L254), `fetch_back` [flow/remote_ops.rs:306](../../crates/dat/src/flow/remote_ops.rs#L306), `start_point` [flow/remote_ops.rs:336](../../crates/dat/src/flow/remote_ops.rs#L336), `sync_refs` [flow/remote_ops.rs:386](../../crates/dat/src/flow/remote_ops.rs#L386), `prepare_review_checkout` (detached checkout at the pinned head, `worktree_intent` around it) [flow/remote_ops.rs:186](../../crates/dat/src/flow/remote_ops.rs#L186), `drop_stale_op` [flow/remote_ops.rs:228](../../crates/dat/src/flow/remote_ops.rs#L228), `op_executor` (the op's recorded worker, else the run's executor) [flow/remote_ops.rs:218](../../crates/dat/src/flow/remote_ops.rs#L218); `settle_op` calls `mcp_restore` before `resume_job` [flow/remote_ops.rs:147](../../crates/dat/src/flow/remote_ops.rs#L147). Details in [04-workers.md](04-workers.md).
- Loop and housekeeping: `poll` [flow/serve.rs:59](../../crates/dat/src/flow/serve.rs#L59), `sweep_surviving_boxes` [flow/serve.rs:98](../../crates/dat/src/flow/serve.rs#L98), `thaw_stranded_boxes` [flow/serve.rs:134](../../crates/dat/src/flow/serve.rs#L134), `stop_crashed_shells` [flow/serve.rs:145](../../crates/dat/src/flow/serve.rs#L145), `recover` [flow/serve.rs:169](../../crates/dat/src/flow/serve.rs#L169), `reap_boxes` [flow/serve.rs:203](../../crates/dat/src/flow/serve.rs#L203), `serve` [flow/serve.rs:251](../../crates/dat/src/flow/serve.rs#L251), `box_keep` (`REAP_ASK_SECS = 86400`) [flow/serve.rs:9-31](../../crates/dat/src/flow/serve.rs#L9), `jobs_to_recover` [flow/serve.rs:45](../../crates/dat/src/flow/serve.rs#L45).

Invariants:
- HEAD of a run's worktree is always the last finished job's commit; uncommitted work belongs to a job that did not finish and is discarded on recovery.
- `planning_rounds` is incremented and saved before the lead/manager call, so restarts cannot reset the cap ([flow/step.rs:309](../../crates/dat/src/flow/step.rs#L309), [flow/planning.rs:92](../../crates/dat/src/flow/planning.rs#L92)). An answer to an `ESCALATED` run (a direction, `retry`, `peers:`) buys another bounded attempt: a light package's lead gets a fresh budget (`planning_rounds = 0`), the team gets one more replan (`min(planning_rounds, MAX) - 1`, so a run escalated by the cap, which holds MAX + 1, may plan once more) ([flow/step.rs:550-557](../../crates/dat/src/flow/step.rs#L550)).
- For worker runs at most one op per run is live; the op is saved in ctx before the job starts and forgotten (then acked) only after its `job_finished` is written.
- `Ctx.worker` is written only by `host::set_host`/`unset_host`. A host is never saved without its `placed` event (one transaction).
- Lock order is always the settings lock, then `App::db`; worker placement and op recording for an unplaced run happen under the settings lock, so `dat worker rm` / a root change cannot race them.

### crates/dat/src/review/

Review track for someone else's PR, plus the team's own pre-PR self-review (`CODE_REVIEW`). Also review-request polling. Both run on any host: a review pass is pinned on this machine, checked out detached on the run's machine, and its diffs are read here (`review_snapshot.rs`).

- Lenses: `LENSES` (`correctness`, `blast_radius`, `ticket_fit`, `simplicity`) [crates/dat/src/review/mod.rs:32](../../crates/dat/src/review/mod.rs#L32); `SECURITY` lens added when `security_relevant(diff)` [review/mod.rs:45](../../crates/dat/src/review/mod.rs#L45), [review/findings.rs:60](../../crates/dat/src/review/findings.rs#L60).
- `Review` (stored in `Ctx.review`; new: `verdict_set`, `carried`, `gen`, `pending`) [review/mod.rs:50](../../crates/dat/src/review/mod.rs#L50); `Pass` (one pass's pinned `head`, `merge_base`, `since`, `gen`) [review/mod.rs:107](../../crates/dat/src/review/mod.rs#L107); `SelfReview` (in `Ctx.self_review`) [review/self_review.rs:192](../../crates/dat/src/review/self_review.rs#L192).
- `review_key` = `<repo>-pr<id>` [review/mod.rs:115](../../crates/dat/src/review/mod.rs#L115); `enqueue_review_with_package` (takes a `HostChoice`; starts `gen` at `db::last_review_gen`) [review/mod.rs:124](../../crates/dat/src/review/mod.rs#L124).
- Pure helpers: `ticket_key` [review/findings.rs:6](../../crates/dat/src/review/findings.rs#L6), `ignored` (lockfiles, `.min.`, `.map`, `.snap`, `dist/`) [review/findings.rs:29](../../crates/dat/src/review/findings.rs#L29), `new_side_lines` [review/findings.rs:40](../../crates/dat/src/review/findings.rs#L40), `files_read` (Read tool calls in a transcript) [review/findings.rs:76](../../crates/dat/src/review/findings.rs#L76), `stop_after` [review/findings.rs:92](../../crates/dat/src/review/findings.rs#L92), `same_claim` [review/findings.rs:103](../../crates/dat/src/review/findings.rs#L103).
- States: `self_review` (reads head, diff and changed files through the run's executor, so worker runs are reviewed too) [review/self_review.rs:6](../../crates/dat/src/review/self_review.rs#L6), `after_self_review` [review/self_review.rs:164](../../crates/dat/src/review/self_review.rs#L164), `review_closed` [review/mod.rs:179](../../crates/dat/src/review/mod.rs#L179), `snapshot` (this pass's diffs from `Ctx.source`, else an old run's worktree) [review/mod.rs:194](../../crates/dat/src/review/mod.rs#L194), `review_context` [review/context.rs:7](../../crates/dat/src/review/context.rs#L7), `review_loop_rounds` [review/rounds.rs:6](../../crates/dat/src/review/rounds.rs#L6), `light_review` [review/rounds.rs:129](../../crates/dat/src/review/rounds.rs#L129), `verify_round` [review/rounds.rs:194](../../crates/dat/src/review/rounds.rs#L194), `draft_ready` (re-offers `carried` comments) [review/my_review.rs:4](../../crates/dat/src/review/my_review.rs#L4), `my_review` [review/my_review.rs:60](../../crates/dat/src/review/my_review.rs#L60), `submit_drafts` (the card's `post`/`skip` becomes a submission) [review/my_review.rs:108](../../crates/dat/src/review/my_review.rs#L108), `post_reviews` [review/my_review.rs:135](../../crates/dat/src/review/my_review.rs#L135), `post_review` [review/my_review.rs:165](../../crates/dat/src/review/my_review.rs#L165), `refuse_stale` [review/my_review.rs:237](../../crates/dat/src/review/my_review.rs#L237), `pass_done` [review/my_review.rs:267](../../crates/dat/src/review/my_review.rs#L267), `review_watch` [review/watch.rs:33](../../crates/dat/src/review/watch.rs#L33).
- Polling: `poll_reviews` (only with `review.auto`; starts through `start_default_run`) [review/watch.rs:63](../../crates/dat/src/review/watch.rs#L63), `all_requests` (12 concurrent, one `me()` per `vcs:api_url`, drafts dropped) [review/requests.rs:5](../../crates/dat/src/review/requests.rs#L5), `list_requests` [review/requests.rs:137](../../crates/dat/src/review/requests.rs#L137).

Invariants: nothing is posted to the VCS until you submit (`my_review` / `review_watch` via `pending_reviews`). A submission stays open until `finish_review` saves its outcome with the next state. A submission is posted only on the head it was made on and only while the PR is still there; otherwise `refuse_stale` posts nothing and keeps my comments as drafts. Comments and the verdict are bound to the reviewed head on GitHub/GitLab. Posted comments are recorded one by one in `Review.posted`, so a resumed post skips them ([review/my_review.rs:60](../../crates/dat/src/review/my_review.rs#L60)); `verdict_set` keeps a retry from setting the verdict twice. A pass never mixes heads: `pending` is saved before anything else and a retry finishes it. Reviewer roles must be read-only. Profile defaults: `min_rounds 2`, `max_rounds 4`, `max_nits 2`, `self_review true`, `auto false` ([crates/dat/src/profile/mod.rs:173](../../crates/dat/src/profile/mod.rs#L173)).

### crates/dat/src/host.rs

Which machine a Flow run is on. New in af3c47e.

- `LOCAL = "local"` (no worker may take the name) [crates/dat/src/host.rs:11](../../crates/dat/src/host.rs#L11); `Host { Local, Worker(name) }` with `parse`, `name`, `worker` [:15](../../crates/dat/src/host.rs#L15).
- `HostChoice { Explicit(Host), Default }`, `from_on` [:44](../../crates/dat/src/host.rs#L44).
- `set_host` (the only writer of `ctx.worker`) [:58](../../crates/dat/src/host.rs#L58), `unset_host` [:64](../../crates/dat/src/host.rs#L64), `default_for` (repo `run_on`, else profile `run_on`, else `local`, via `Profile::default_host`) [:71](../../crates/dat/src/host.rs#L71), `choose` (explicit hosts are set at once) [:76](../../crates/dat/src/host.rs#L76).
- `HostWait { resume_state, wait_started_at, next_probe, why }` (kept apart from `prev_state`) [:85](../../crates/dat/src/host.rs#L85); `HostUnavailable` error [:95](../../crates/dat/src/host.rs#L95); `wait_cause` (`HostUnavailable` or `WorkerLost` mean wait, anything else escalates) [:108](../../crates/dat/src/host.rs#L108); `placed_event` [:128](../../crates/dat/src/host.rs#L128).
- `upgrade_runs` (run by `db::open`: runs saved before hosts get the machine they were on as an explicit choice; idempotent; takes the write lock only when a run needs it; unparsable ctx left alone) [:150](../../crates/dat/src/host.rs#L150).

### crates/dat/src/review_snapshot.rs

A PR review pass's diffs, read on this machine from pinned commits, so the team loop, light review, posting anchors and the app's Code review pane see the same bytes whichever machine has the checkout. New in af3c47e.

- `Part { base, diff, changed }`, `Snapshot { full, incremental }`, `pass()` (incremental if any) [crates/dat/src/review_snapshot.rs:10](../../crates/dat/src/review_snapshot.rs#L10), [:17](../../crates/dat/src/review_snapshot.rs#L17).
- `take(repo, head, merge_base, since)`: commit ids only (`git::valid_sha`), then `git::diff_refs` and `git::changed_files_refs` for `merge_base...head` and `since...head` [:31](../../crates/dat/src/review_snapshot.rs#L31). Works on a checkout, a bare clone, or a repo without an origin.

### crates/dat/src/db.rs

SQLite open and small helpers. Schema text lives in `crates/core/src/schema.rs`.

- `open`: WAL, `busy_timeout=5000`, runs `SCHEMA`, adds late columns, then `host::upgrade_runs` [crates/dat/src/db.rs:8](../../crates/dat/src/db.rs#L8).
- `request_move` (refuses a `DONE` run or one that `has_work`; `INSERT OR REPLACE` into `move_requests`) [:68](../../crates/dat/src/db.rs#L68).
- `Cleanup` [:165](../../crates/dat/src/db.rs#L165), `add_cleanup` [:190](../../crates/dat/src/db.rs#L190), `due_cleanups` [:199](../../crates/dat/src/db.rs#L199), `cleanups_on` (a key's rows on one host, due or not; or due ones everywhere) [:207](../../crates/dat/src/db.rs#L207), `last_review_gen` (max of the run's and its pending cleanups' generations) [:215](../../crates/dat/src/db.rs#L215).
- `now` (unix seconds) [:24](../../crates/dat/src/db.rs#L24), `event` [:31](../../crates/dat/src/db.rs#L31).
- `close_orphan_jobs` writes `job_finished` with `interrupted: dat serve stopped` for every unmatched `job_started` [:47](../../crates/dat/src/db.rs#L47).
- `request_stop` inserts into `stop_requests` unless the run is `DONE` [:58](../../crates/dat/src/db.rs#L58).
- `CredState` [:80](../../crates/dat/src/db.rs#L80), `cred_state` (missing row = `available`) [:95](../../crates/dat/src/db.rs#L95), `save_cred_state` (also one `quota_samples` row per fresh reading) [:121](../../crates/dat/src/db.rs#L121).
- `inbox_once` / `inbox_close` (dedupe by `(team_id, kind)` open item) [:143](../../crates/dat/src/db.rs#L143), [:158](../../crates/dat/src/db.rs#L158).

### crates/dat/src/executor/

The `Executor` trait: every operation on a run's machine (worktree, agent job, gates, git, boxes). `LocalExecutor` is this machine.

- Constants: `DEFAULT_HISTORY_DEPTH = 20`, `REFS_DEPTH = 1`, `MAX_REF_BRANCHES = 1000` [crates/dat/src/executor/mod.rs:31-37](../../crates/dat/src/executor/mod.rs#L31); `MAX_SOCKET_PATH = 107` [executor/shell.rs:4](../../crates/dat/src/executor/shell.rs#L4).
- Specs: `JobSpec` (serializable; `mcp` skipped so it never leaves this machine, `worker_mcp` carries only key and server names to a worker) [executor/mod.rs:43](../../crates/dat/src/executor/mod.rs#L43), `GateSpec` [executor/mod.rs:128](../../crates/dat/src/executor/mod.rs#L128), `ShippedFile` [executor/mod.rs:163](../../crates/dat/src/executor/mod.rs#L163), `GateKind { Setup, Tests, Green }` [executor/mod.rs:176](../../crates/dat/src/executor/mod.rs#L176), `GitOp` [executor/mod.rs:185](../../crates/dat/src/executor/mod.rs#L185), `WorktreeSpec` [executor/mod.rs:232](../../crates/dat/src/executor/mod.rs#L232), `SyncSpec` [executor/mod.rs:248](../../crates/dat/src/executor/mod.rs#L248), `FetchSpec` [executor/mod.rs:273](../../crates/dat/src/executor/mod.rs#L273), `Reaped` [executor/mod.rs:283](../../crates/dat/src/executor/mod.rs#L283).
- `trait Executor` [executor/mod.rs:288](../../crates/dat/src/executor/mod.rs#L288) (`mcp_restore` re-registers a worker op's MCP grant before a resume; no-op locally [executor/mod.rs:312](../../crates/dat/src/executor/mod.rs#L312)); `WorkerMcp { key, servers, endpoint }` [executor/mod.rs:86](../../crates/dat/src/executor/mod.rs#L86); typed git helpers on `dyn Executor` (`head`, `diff`, `commit_all`, `snapshot_tree`, `put_back`, `reset_to`, `rebase`, `squash`) [executor/mod.rs:336-376](../../crates/dat/src/executor/mod.rs#L336).
- `box_socket_dir` (0700 dir `data/jobs/<job>.box`, fallback `data/b/<8>`) [executor/shell.rs:9](../../crates/dat/src/executor/shell.rs#L9), `event_sink` [executor/mod.rs:398](../../crates/dat/src/executor/mod.rs#L398), `BoxShell` / `close_shell` [executor/shell.rs:27](../../crates/dat/src/executor/shell.rs#L27), [executor/shell.rs:58](../../crates/dat/src/executor/shell.rs#L58).
- `scrubbed`: every git and gate error leaves the executor through `stack::scrub` [executor/local.rs:5](../../crates/dat/src/executor/local.rs#L5).
- `LocalExecutor` [executor/local.rs:39](../../crates/dat/src/executor/local.rs#L39): `run_agent` (ensure network, settle worktree, open box shell, `runner::run_with`, close shell) [executor/local.rs:113](../../crates/dat/src/executor/local.rs#L113); `prepare_worktree` at `data/worktrees/<key>` [executor/local.rs:213](../../crates/dat/src/executor/local.rs#L213); `restart` removes the setup marker [executor/local.rs:274](../../crates/dat/src/executor/local.rs#L274); `forget` tears down box and worktree [executor/local.rs:284](../../crates/dat/src/executor/local.rs#L284); `resume_job` always fails locally ("did not survive the restart") [executor/local.rs:315](../../crates/dat/src/executor/local.rs#L315); `gate` [executor/local.rs:323](../../crates/dat/src/executor/local.rs#L323); `git` settles first [executor/local.rs:341](../../crates/dat/src/executor/local.rs#L341).

Note: despite older wording, "executor" here is not where push/PR/comment happen. Those are in `flow/` (`publish`, `pr_draft`, `pr_ready`) and `review/` (`post_review`) calling `git/` / `vcs.rs` directly; the module doc says so at [executor/mod.rs:4](../../crates/dat/src/executor/mod.rs#L4).

### crates/dat/src/gates.rs

Runs repos.yaml commands. Plain repos run each command in a throwaway container on the agents network behind the proxy; `stack:` repos delegate to `stack::exec` ([03-stacks-and-boxes.md](03-stacks-and-boxes.md)). `setup_host` runs on the host.

Agents with Bash, egress, and a workspace can run a plain repository's configured checks
directly with `dat-box -- 'lint'`, `dat-box -- 'typecheck'`, `dat-box -- 'test'`, or
`dat-box -- 'build'`. Only configured names are accepted; this interface cannot invoke
setup or arbitrary host commands. It uses the repository's image and prepared worktree,
returns check output directly, and restores protected files after each call. Passing with
a local dependency overlay does not verify the packages CI installs from the lockfile.

- `REGISTRIES` (npm, yarn, packagist always allowed) [crates/dat/src/gates.rs:10](../../crates/dat/src/gates.rs#L10); `OUTPUT_TAIL = 6000` bytes [:11](../../crates/dat/src/gates.rs#L11), `tail` [:14](../../crates/dat/src/gates.rs#L14).
- `GateResult { name, ok, output }` [:21](../../crates/dat/src/gates.rs#L21); `report` (for `dat stack gate`) [:29](../../crates/dat/src/gates.rs#L29).
- `run_cmd`: `docker run --rm --init`, `--read-only`, tmpfs `/tmp` 2g, `--cap-drop ALL`, `no-new-privileges`, 4g memory, 2 CPUs, per-gate proxy key, worktree at `/work`, `CI=true`; past 3600 s it fails and its container is removed, like a box gate [:38](../../crates/dat/src/gates.rs#L38).
- `marker(wt)` = `<wt>.setup-done` [:112](../../crates/dat/src/gates.rs#L112); `deps_stamp` hashes setup commands plus manifests and lockfiles at top level and one dir down [:118](../../crates/dat/src/gates.rs#L118).
- `run_host`: `sh -c` in the worktree, provider token as `GITHUB_TOKEN`/`GITLAB_TOKEN`, git hooks and fsmonitor off, 900 s timeout [:146](../../crates/dat/src/gates.rs#L146).
- `setup` [:176](../../crates/dat/src/gates.rs#L176), `tests` [:199](../../crates/dat/src/gates.rs#L199), `green` (lint, typecheck, test, build; stop at first failure) [:210](../../crates/dat/src/gates.rs#L210).

For the local AYM ui11 migration, append `bash /absolute/dat/scripts/aym-ui-overlay.sh /absolute/ui-checkout /absolute/aym-worktree`
to `commands.setup_host` after dependency installation in `config/local/<profile>/repos.yaml`.
The script builds the configured UI checkout and overlays its packed packages into that worktree's
`frontend_v2/node_modules`, preserves nested dependencies, and clears build/typecheck caches.
Use a frozen dependency install to keep the migration's manifest and lockfile unchanged. Remove
the temporary override when the matching UI packages are published. This needs the UI checkout
and its build dependencies on the laptop; it does not use the shared AYM Docker stack.

### crates/dat/src/pool.rs

Credential choice and quota bookkeeping from stream signals.

- `SATURATE_AT = 0.9`, `FALLBACK_WAIT_SECS = 5 h` [crates/dat/src/pool.rs:8-9](../../crates/dat/src/pool.rs#L8).
- `usable`: `invalid` never; `exhausted`/`saturating` only once `until <= now` [:11](../../crates/dat/src/pool.rs#L11).
- `select` [:21](../../crates/dat/src/pool.rs#L21); `window_now` [:49](../../crates/dat/src/pool.rs#L49); `span` [:57](../../crates/dat/src/pool.rs#L57); `apply` [:66](../../crates/dat/src/pool.rs#L66).

### crates/dat/src/tracker.rs

Issue tracker adapters: Jira REST (email + token), Jira via `acli` (browser login), and `local` YAML files.

- `Comment` [crates/dat/src/tracker.rs:11](../../crates/dat/src/tracker.rs#L11), `Issue` [:24](../../crates/dat/src/tracker.rs#L24).
- `Issue::triggered` (a comment by me containing the keyword) [:52](../../crates/dat/src/tracker.rs#L52); `content_hash` (summary, description, my comments only) [:58](../../crates/dat/src/tracker.rs#L58); `fnv1a` [:66](../../crates/dat/src/tracker.rs#L66).
- `Tracker` enum [:70](../../crates/dat/src/tracker.rs#L70); `connect` (no `JIRA_EMAIL`/`JIRA_TOKEN` means `acli`; accountId cached in `data/cache/jira-me`) [:78](../../crates/dat/src/tracker.rs#L78); `search` (max 100; acli path views each key with 16 in parallel, keeps JQL order) [:118](../../crates/dat/src/tracker.rs#L118); `get` [:171](../../crates/dat/src/tracker.rs#L171); `comment` (local: appends to `<KEY>.comments.log`) [:196](../../crates/dat/src/tracker.rs#L196).
- `FIELDS` [:249](../../crates/dat/src/tracker.rs#L249), `jira_issue` [:252](../../crates/dat/src/tracker.rs#L252), `adf_text` [:288](../../crates/dat/src/tracker.rs#L288), `to_adf` [:309](../../crates/dat/src/tracker.rs#L309).

### crates/dat/src/vcs.rs

PR and CI adapter: `Hosted` (GitHub/GitLab, in `hosted_vcs.rs`), Bitbucket Cloud (REST with `BITBUCKET_EMAIL`/`BITBUCKET_TOKEN`, else `bkt api`), and `local` (JSON files under `data/local/prs`).

- `Pr` [crates/dat/src/vcs.rs:12](../../crates/dat/src/vcs.rs#L12), `Ci { None, Pending, Success, Failed { url } }` [:18](../../crates/dat/src/vcs.rs#L18), `Vcs` [:26](../../crates/dat/src/vcs.rs#L26), `for_repo` [:36](../../crates/dat/src/vcs.rs#L36), `fetch_ref` [:54](../../crates/dat/src/vcs.rs#L54).
- `create_pr` [:95](../../crates/dat/src/vcs.rs#L95), `update_pr` [:166](../../crates/dat/src/vcs.rs#L166), `pr_state` [:188](../../crates/dat/src/vcs.rs#L188), `pr_comments` [:204](../../crates/dat/src/vcs.rs#L204), `ci` (local is always `Success`) [:235](../../crates/dat/src/vcs.rs#L235), `ci_log` (tail via `gates::tail`) [:259](../../crates/dat/src/vcs.rs#L259).
- Review track: `me` [:283](../../crates/dat/src/vcs.rs#L283), `review_requests` [:295](../../crates/dat/src/vcs.rs#L295), `pr_info` [:326](../../crates/dat/src/vcs.rs#L326), `post_comment` [:342](../../crates/dat/src/vcs.rs#L342), `set_review` [:365](../../crates/dat/src/vcs.rs#L365). Both take the reviewed `head`: GitHub and GitLab bind the comment and verdict to it; Bitbucket has no binding, so the caller's head check is the only guard.
- `PrInfo` [:391](../../crates/dat/src/vcs.rs#L391), `bkt` [:446](../../crates/dat/src/vcs.rs#L446), `job_id` [:464](../../crates/dat/src/vcs.rs#L464), `local_page` (HTML review page for sandbox PRs) [:473](../../crates/dat/src/vcs.rs#L473), `aggregate` (Bitbucket statuses) [:506](../../crates/dat/src/vcs.rs#L506).

### crates/dat/src/hosted_vcs.rs

GitHub and GitLab REST implementation behind `Vcs::Hosted`.

- `Hosted::new`: token from `config::provider_token` (Settings secret, else gh/glab login); API URL must be HTTPS with no credentials, query or fragment; 45 s timeout; redirects off [crates/dat/src/hosted_vcs.rs:32](../../crates/dat/src/hosted_vcs.rs#L32).
- `request_url` never logs provider bodies [:94](../../crates/dat/src/hosted_vcs.rs#L94); `pages` (100 per page, at most 1000 pages) [:139](../../crates/dat/src/hosted_vcs.rs#L139).
- `create_pr` (GitLab draft via `Draft: ` title prefix) [:170](../../crates/dat/src/hosted_vcs.rs#L170), `update_pr` (GitHub draft flip via GraphQL) [:232](../../crates/dat/src/hosted_vcs.rs#L232), `review_requests` [:290](../../crates/dat/src/hosted_vcs.rs#L290), `pr_comments` [:312](../../crates/dat/src/hosted_vcs.rs#L312), `post_comment` [:338](../../crates/dat/src/hosted_vcs.rs#L338), `set_review` (GitHub review with `commit_id`; GitLab request_changes = unapprove + note) [:408](../../crates/dat/src/hosted_vcs.rs#L408), `ci` (commit status + check runs) [:455](../../crates/dat/src/hosted_vcs.rs#L455), `ci_log` (follows GitHub's signed redirect without the token) [:504](../../crates/dat/src/hosted_vcs.rs#L504).
- `ci_status` (fails closed on `failed|failure|error|canceled`) [:570](../../crates/dat/src/hosted_vcs.rs#L570), `info` (maps to `OPEN|MERGED|DECLINED`) [:590](../../crates/dat/src/hosted_vcs.rs#L590).

### crates/dat/src/git/

Host git on run worktrees and source checkouts. Every call is hardened and, for dat worktrees, pinned to a recorded git dir so an agent rewriting `.git` cannot redirect host git.

- `git_cmd` [crates/dat/src/git/mod.rs:23](../../crates/dat/src/git/mod.rs#L23), `pinned_git_dir` [git/pin.rs:21](../../crates/dat/src/git/pin.rs#L21), `trusted_git_dir` (migration checks for pre-pin worktrees) [git/pin.rs:37](../../crates/dat/src/git/pin.rs#L37), `check_run_worktree` (key `chat` reserved) [git/pin.rs:5](../../crates/dat/src/git/pin.rs#L5).
- `fetch_all` (at most every 600 s per git dir, 120 s timeout) [git/mod.rs:62](../../crates/dat/src/git/mod.rs#L62).
- Worktree lifecycle: `prepare` [git/mod.rs:79](../../crates/dat/src/git/mod.rs#L79), `restart` [git/mod.rs:129](../../crates/dat/src/git/mod.rs#L129), `remove_worktree` [git/mod.rs:452](../../crates/dat/src/git/mod.rs#L452).
- Review pins: `PrPins` [git/review_refs.rs:5](../../crates/dat/src/git/review_refs.rs#L5), `fetch_pr` (fetches the PR and its destination into the source checkout and pins `refs/dat/<key>/<gen>/head`, `/base`, and `/since` when the last reviewed head is an ancestor) [git/review_refs.rs:14](../../crates/dat/src/git/review_refs.rs#L14), `prepare_detached` (make or move a detached checkout, never fetches) [git/mod.rs:334](../../crates/dat/src/git/mod.rs#L334), `check_review_key` [git/review_refs.rs:44](../../crates/dat/src/git/review_refs.rs#L44), `drop_review_refs` (generations below `below`, plus pre-generation flat refs) [git/review_refs.rs:52](../../crates/dat/src/git/review_refs.rs#L52).
- Checkpoints: `head` [git/mod.rs:144](../../crates/dat/src/git/mod.rs#L144), `commit_all` (`add -A`, hooks off) [git/mod.rs:150](../../crates/dat/src/git/mod.rs#L150), `reset_to` (`reset --hard` + `clean -qfd`) [git/mod.rs:271](../../crates/dat/src/git/mod.rs#L271), `squash` (`reset --soft` + one commit) [git/mod.rs:311](../../crates/dat/src/git/mod.rs#L311), `rebase` (aborts and returns conflicting paths) [git/mod.rs:321](../../crates/dat/src/git/mod.rs#L321).
- Read-only paths: `snapshot_tree` [git/mod.rs:196](../../crates/dat/src/git/mod.rs#L196), `put_back` (returns a count, never names) [git/mod.rs:226](../../crates/dat/src/git/mod.rs#L226).
- Diffs always `--no-ext-diff --no-textconv`: `diff` [git/mod.rs:278](../../crates/dat/src/git/mod.rs#L278), `diff_refs` [git/mod.rs:296](../../crates/dat/src/git/mod.rs#L296), `changed_files` [git/mod.rs:410](../../crates/dat/src/git/mod.rs#L410), `changed_files_refs` (from any checkout or bare clone) [git/mod.rs:415](../../crates/dat/src/git/mod.rs#L415).
- Publish: `push` (`--force-with-lease`, `branch:remote`) [git/push.rs:5](../../crates/dat/src/git/push.rs#L5), `push_ref` [git/push.rs:47](../../crates/dat/src/git/push.rs#L47), `update_ref` [git/mod.rs:478](../../crates/dat/src/git/mod.rs#L478), `fresh_start` [git/mod.rs:518](../../crates/dat/src/git/mod.rs#L518).
- Validation: `valid_sha` [git/refname.rs:5](../../crates/dat/src/git/refname.rs#L5), `check_branch` [git/refname.rs:11](../../crates/dat/src/git/refname.rs#L11), `refname_ok` [git/refname.rs:25](../../crates/dat/src/git/refname.rs#L25), `branch_tips` [git/mod.rs:571](../../crates/dat/src/git/mod.rs#L571).

### crates/core/src/git.rs

Shared low-level git command builders.

- `pin_path` = `<wt>.gitdir` [crates/core/src/git.rs:11](../../crates/core/src/git.rs#L11), `read_pin` [:18](../../crates/core/src/git.rs#L18).
- `set_worker_mode` / `worker_mode` [:32](../../crates/core/src/git.rs#L32).
- `hardened`: `core.fsmonitor=false`, `core.hooksPath=/dev/null`; in worker mode also no system/global config or attributes file [:42](../../crates/core/src/git.rs#L42).
- `cmd_in` (sets `GIT_DIR`/`GIT_WORK_TREE`) [:54](../../crates/core/src/git.rs#L54), `pinned_cmd` [:64](../../crates/core/src/git.rs#L64).
- `range_diff_cmd` (hardened `git diff base...head` of two commit ids in a checkout or bare clone; the app's Code review pane uses it) [:77](../../crates/core/src/git.rs#L77).

### crates/core/src/model.rs

- `IssueState` (22 variants, `WaitingHost` new) [crates/core/src/model.rs:8](../../crates/core/src/model.rs#L8); `Event` [:37](../../crates/core/src/model.rs#L37).

### crates/core/src/quota.rs

Estimates quota percentage points each job used.

- `Sample`, `JobSpan` [crates/core/src/quota.rs:10](../../crates/core/src/quota.rs#L10), [:20](../../crates/core/src/quota.rs#L20).
- `per_job`: for each pair of consecutive readings of one credential, the rise is split among that credential's jobs overlapping the interval, weighted by cost times overlap fraction; a rise with no job is not allocated [:28](../../crates/core/src/quota.rs#L28).
- `load` (reads `quota_samples` and `job_finished` events) [:67](../../crates/core/src/quota.rs#L67); `rise` (a newer reset time means a new window counted from 0) [:92](../../crates/core/src/quota.rs#L92).

### crates/dat/src/redact.rs

Collects secret values from mounted `files:` and replaces them with `[redacted]`. Used by `stack/` (`scrub`, box start errors) and `boxshell` (streamed output, events); see [03-stacks-and-boxes.md](03-stacks-and-boxes.md).

- `secrets` (JSON strings at any depth, `KEY=VALUE` / `key: value` lines incl. multi-line quoted values; also `\/`-escaped forms; longest first; unreadable file is an error) [crates/dat/src/redact.rs:14](../../crates/dat/src/redact.rs#L14).
- `keep` (at least 8 chars; 2+ character classes or 12+ chars; not numeric, boolean, path-like, localhost or 127.*) [:102](../../crates/dat/src/redact.rs#L102).
- `redact` [:116](../../crates/dat/src/redact.rs#L116), `redact_json` (keys too) [:121](../../crates/dat/src/redact.rs#L121), `LineRedactor` (`push`, `flush`, `finish`) [:133](../../crates/dat/src/redact.rs#L133).

### crates/dat/src/app_packages.rs

- `AppPackage { Coding, Reviews, Chat }`, `defaults()` = all three [crates/dat/src/app_packages.rs:6](../../crates/dat/src/app_packages.rs#L6).
- `features` (`tickets` always true) [:20](../../crates/dat/src/app_packages.rs#L20). Read via `Profile::features` ([crates/dat/src/profile/mod.rs:353](../../crates/dat/src/profile/mod.rs#L353)). Gates: serve's tracker connect and recovery, `poll` vs `poll_reviews`, `step` skipping runs of a disabled feature ([flow/step.rs:148](../../crates/dat/src/flow/step.rs#L148)), and `dat start|review` refusing.

## Flows

### Serve loop tick

```mermaid
flowchart TD
  A["main.rs Cmd::Serve loop"] --> B["load profile, agents, creds, tracker"]
  B --> C["db::close_orphan_jobs"]
  C --> D["App::serve"]
  D --> E["thaw_stranded_boxes"]
  E --> F{"coding or reviews?"}
  F -- yes --> G["sweep_surviving_boxes, stop_crashed_shells, recover"]
  F -- no --> H["spawn reap_boxes"]
  G --> H
  H --> I{"settings revision changed?"}
  I -- "yes, no active steps" --> A
  I -- "yes, steps active" --> W1["sleep 1 s"] --> I
  I -- no --> J{"now >= next_poll?"}
  J -- yes --> K["spawn poll and poll_reviews (one pass at a time), next in 300 s"]
  J -- no --> L
  K --> L{"now >= next_reap?"}
  L -- yes --> M["spawn reap_boxes, every 60 s"]
  L -- no --> N
  M --> N["mcp_recheck every 60 s"]
  N --> N2["spawn run_cleanups every 60 s"]
  N2 --> O["for each key with state != DONE"]
  O --> P{"insert into active?"}
  P -- "already there" --> O
  P -- new --> Q["tokio::spawn step_cancellable then remove from active"]
  Q --> O
  O --> R["sleep 5 s"] --> I
```

`App::serve` is at [flow/serve.rs:251](../../crates/dat/src/flow/serve.rs#L251). The settings revision hashes the profile, repos, agents, credentials and `.env` files ([settings/mod.rs:200](../../crates/dat/src/settings/mod.rs#L200)); a change returns from `serve` once no step is active, and `main.rs` rebuilds the `App` ([main.rs:376](../../crates/dat/src/main.rs#L376)), handing it the same `ServeShared` so an old cleanup pass and a new one never overlap. The cleanup pass is spawned at [flow/serve.rs:304](../../crates/dat/src/flow/serve.rs#L304). Runs are visited in `created_at` order ([flow/serve.rs:319](../../crates/dat/src/flow/serve.rs#L319)).

### Job dispatch and concurrency

```mermaid
sequenceDiagram
  participant S as step
  participant A as agent_job
  participant P as pool select
  participant E as Executor
  participant D as state.db
  S->>A: role, input
  A->>A: resolve agent from package or agents.yaml
  A->>A: box_shell and refs
  A->>A: acquire sem permit, local jobs only
  A->>A: refuse a writable role on a PR review
  A->>A: settle or reuse remote op if any
  A->>E: images_ready, new worker jobs only
  A->>A: mcp_prepare, grant (worker_grant on a worker)
  loop up to creds plus 3 attempts
    A->>E: head of worktree as checkpoint
    A->>P: select credential with running counts
    P-->>A: credential or None
    A->>D: job_started
    A->>D: worker runs save remote_op with its worker first
    A->>E: agent_job with JobSpec
    E-->>A: Outcome
    A->>D: save_cred_state and job_finished
    A->>E: put back read-only paths
    alt quota or auth error
      A->>E: reset_to checkpoint
    else transient error
      A->>E: reset_to checkpoint then sleep 30, 60, 90 s
    else ok structured output
      A->>E: commit wip and fetch back
      A-->>S: output with _job id
    end
  end
  A-->>S: NoQuota
```

Concurrency has three limits: `App.sem` (`--max-jobs`, default 3) for this machine's jobs ([flow/job.rs:203](../../crates/dat/src/flow/job.rs#L203)), per-credential `max_concurrent` via `App.running` ([flow/job.rs:297-305](../../crates/dat/src/flow/job.rs#L297)), and a worker's own `jobs:`. A step holds no permit while waiting for gates; the permit is taken only for the job call. Output `status: blocked` fails the step ([flow/job.rs:438](../../crates/dat/src/flow/job.rs#L438)). A finished job without structured output gets one tool-less `finalize` call (Read only, 2 turns) fed its final report ([flow/job.rs:452](../../crates/dat/src/flow/job.rs#L452)); running out of turns commits a wip and returns `OutOfTurns` ([flow/job.rs:26](../../crates/dat/src/flow/job.rs#L26)).

### Step, cancellation and outcome mapping

```mermaid
flowchart TD
  A["step_cancellable"] --> B{"stop_requests row appears? polled every 250 ms"}
  B -- yes --> C["drop step future, close open job_started, save DONE, ack op"]
  B -- "step finishes" --> D["step"]
  D --> E{"feature enabled for this track?"}
  E -- no --> Z["no-op"]
  E -- yes --> MV["apply_move if a move_requests row exists"]
  MV --> F["take_reviews from app, issue track only"]
  F --> G{"request_changes in LOCAL_REVIEW, CI_WAIT, UAT, PR_READY, PR_MONITOR, ESCALATED?"}
  G -- yes --> H["save PLANNING"]
  G -- no --> I["handle: waiting_host, or resolve_host and check_host, then the state"]
  I --> J{"result"}
  J -- "Ok next" --> K["save next, prev = old state if changed"]
  J -- NoQuota --> L["save WAITING_QUOTA"]
  J -- "HostUnavailable or WorkerLost" --> HW["host_wait set, save WAITING_HOST"]
  J -- "other error" --> M["inbox escalation, save ESCALATED, prev = state the wait left"]
```

`step_cancellable` [flow/step.rs:59](../../crates/dat/src/flow/step.rs#L59), `step` [flow/step.rs:144](../../crates/dat/src/flow/step.rs#L144). An app review with `approve` in `LOCAL_REVIEW` moves straight to `PR_DRAFT` ([flow/step.rs:182-191](../../crates/dat/src/flow/step.rs#L182)). For a non-`team` package a change request resets `planning_rounds` to 0; for `team` it decrements by one ([flow/step.rs:196](../../crates/dat/src/flow/step.rs#L196)).

### Host selection

```mermaid
flowchart TD
  S0["dat start, chat, review, app, poll, poll_reviews"] --> S1["start_run: settings lock"]
  S1 --> S2{"--on given?"}
  S2 -- "worker" --> S3["check_worker on a fresh profile read: unknown fails, draining fails"]
  S2 -- "local" --> S4
  S2 -- "no, Default" --> S4
  S3 --> S4["IMMEDIATE tx: enqueue with host::choose, check_run_key"]
  S4 --> S5{"Explicit?"}
  S5 -- yes --> S6["ctx.host set, placed event reason --on"]
  S5 -- no --> S7["ctx.host None, host_choice Default"]
  S6 --> H0
  S7 --> H0["each step: handle"]
  H0 --> H1{"host or worker set, repo unknown, or an op on a worker?"}
  H1 -- yes --> H5
  H1 -- no --> H2["resolve_host: default_for = repo run_on, else profile run_on, else local"]
  H2 --> H3{"worker?"}
  H3 -- no --> H4["one tx: ctx.host and placed event"]
  H3 -- yes --> H3a["settings lock: check_worker, check_run_key, check_loaded_worker"]
  H3a -- ok --> H4
  H3a -- "draining or changed" --> W["HostUnavailable"]
  H4 --> H5{"worker_free state?"}
  H5 -- yes --> RUN["state handler"]
  H5 -- no --> H6["check_host: probe within 10 s"]
  H6 -- fails --> W
  H6 -- ok --> H7{"remote_op present?"}
  H7 -- yes --> RUN
  H7 -- no --> H8["images_ready within 15 s"]
  H8 -- "out of date" --> W
  H8 -- ok --> RUN
  W --> WH["WAITING_HOST, resume_state = state"]
```

`start_run` [flow/start.rs:64](../../crates/dat/src/flow/start.rs#L64), `enqueue_with_package` [flow/start.rs:9](../../crates/dat/src/flow/start.rs#L9), `resolve_host` [flow/hosts.rs:163](../../crates/dat/src/flow/hosts.rs#L163), `check_host` / `host_ready` [flow/hosts.rs:212](../../crates/dat/src/flow/hosts.rs#L212), `images_ready` [flow/hosts.rs:256](../../crates/dat/src/flow/hosts.rs#L256), `Profile::default_host` ([profile/mod.rs:341](../../crates/dat/src/profile/mod.rs#L341)). `run_on` is accepted only in `config/local/<profile>/` (profile and repos); the team files refuse it ([profile/mod.rs:285](../../crates/dat/src/profile/mod.rs#L285)). A worker-free state does not fail on a placement error; it is placed (or escalates) when a state needs the worker. Until the repo is known, a `Default` run's jobs (the refiner) use the profile default via `run_host`, and the op records its worker so it is followed there even if the default changes. Triage that changes the repo of a `Default` run with no work un-places it (`switch_repo`).

### Waiting for the host and moving a run

```mermaid
stateDiagram-v2
  [*] --> RUN_STATE
  RUN_STATE --> WAITING_HOST: HostUnavailable or WorkerLost
  WAITING_HOST --> WAITING_HOST: probe every 60 s fails
  WAITING_HOST --> RUN_STATE: host_ready ok, back to resume_state
  WAITING_HOST --> WAITING_HOST: after host_wait minutes, inbox host_wait
  WAITING_HOST --> DONE: answer stop
  WAITING_HOST --> ESCALATED: error that is not a wait
  RUN_STATE --> RUN_STATE: apply_move before the step, no worktree yet
```

`waiting_host` [flow/hosts.rs:278](../../crates/dat/src/flow/hosts.rs#L278): the inbox card (`host_wait`, after `profile.host_wait` minutes, default 15) shows `can_move` from `has_work`; any answer other than `stop` restarts the wait and probes at once. A `VersionMismatch` from a probe escalates at once. `apply_move` [flow/hosts.rs:346](../../crates/dat/src/flow/hosts.rs#L346) reads a `move_requests` row at the start of every step: refused (`move_refused` event, note) when the run is `DONE`, already there, or `has_work`; otherwise it cancels and acks a left-over op, clears `synced_sha`, sets an explicit host, closes a `host_wait` card, and writes `moved` in one transaction. A worktree (or `worktree_intent`) pins the run to its machine.

### Ticket state machine

Drawn from `handle` ([flow/step.rs:234-259](../../crates/dat/src/flow/step.rs#L234)) and the functions it calls. Every non-waiting state can also go to `ESCALATED` (any error), `WAITING_QUOTA` (`NoQuota`) and `WAITING_HOST` (its worker unavailable, see above), and any state goes to `DONE` on stop.

```mermaid
stateDiagram-v2
  [*] --> DETECTED
  DETECTED --> TRIAGE
  TRIAGE --> PLANNING: ready, repo known, required fields present
  TRIAGE --> NEEDS_INFO: questions
  NEEDS_INFO --> TRIAGE: answer
  PLANNING --> PLAN_REVIEW: size big, too many chunks or label
  PLANNING --> CHUNKS: team package
  PLANNING --> PLANNING: light lead out of turns or gates failed
  PLANNING --> LOCAL_REVIEW: light, review_before_pr
  PLANNING --> PR_DRAFT: light, no review_before_pr
  PLAN_REVIEW --> CHUNKS: approve
  PLAN_REVIEW --> PLANNING: corrections
  CHUNKS --> CODE_REVIEW: all chunks done
  CODE_REVIEW --> PLANNING: blockers, first time only
  CODE_REVIEW --> LOCAL_REVIEW: review_before_pr
  CODE_REVIEW --> PR_DRAFT: no review_before_pr
  VERIFY --> LOCAL_REVIEW
  VERIFY --> PR_DRAFT
  LOCAL_REVIEW --> PR_DRAFT: approve
  LOCAL_REVIEW --> PLANNING: corrections
  PR_DRAFT --> PLANNING: gates fail after rebase
  PR_DRAFT --> CI_WAIT: pushed, PR created or updated
  CI_WAIT --> CI_WAIT: pending, missing log, or failure already attempted
  CI_WAIT --> UAT: success or no CI ever reported after 30 min
  CI_WAIT --> PLANNING: new failure log or supplied evidence
  UAT --> PR_READY
  PR_READY --> PR_MONITOR
  PR_MONITOR --> PLANNING: new PR comments
  PR_MONITOR --> DONE: PR not open
  ESCALATED --> TRIAGE: no repo yet or untouched
  ESCALATED --> PLANNING: direction
  ESCALATED --> DONE: stop
  WAITING_QUOTA --> DONE: stop
  DONE --> [*]
```

Not drawn to keep it readable: `ESCALATED` with `retry` and `WAITING_QUOTA` with quota available both return to `prev_state` ([flow/step.rs:590](../../crates/dat/src/flow/step.rs#L590), [flow/step.rs:283-286](../../crates/dat/src/flow/step.rs#L283)). `VERIFY` is handled (`before_pr`) but no code transitions into it. `UAT` passes straight to `PR_READY` ([flow/step.rs:420](../../crates/dat/src/flow/step.rs#L420)). A tracker update with a new content hash moves `NEEDS_INFO` back to `TRIAGE` ([flow/serve.rs:82](../../crates/dat/src/flow/serve.rs#L82)).

### Triage and planning

```mermaid
flowchart TD
  T["triage: refiner agent"] --> T1["set repo if in profile, acceptance, fields"]
  T1 --> T2{"existing_pr id and untouched?"}
  T2 -- yes --> T3["adopt_pr: continue open PR branch"]
  T2 -- no --> T4
  T3 --> T4{"ready, repo, no missing fields?"}
  T4 -- yes --> P0["PLANNING"]
  T4 -- no --> NI["inbox needs_info, NEEDS_INFO"]
  P0 --> P1{"planning_rounds over 4?"}
  P1 -- yes --> ESC["error, ESCALATED"]
  P1 -- no --> P2["ensure_worktree: prepare, setup gate (fatal only before the baseline), baseline tests once"]
  P2 --> P3{"brief exists?"}
  P3 -- no --> P4["scout agent"]
  P3 -- yes --> P5
  P4 --> P5["manager agent with feedback, previous plan and done_chunks"]
  P5 --> P6{"chunks empty?"}
  P6 -- yes --> ESC
  P6 -- no --> P7{"size big, chunks over max_chunks, or label?"}
  P7 -- yes --> PR["inbox plan_review, PLAN_REVIEW"]
  P7 -- no --> CH["CHUNKS"]
```

`triage` [flow/triage.rs:17](../../crates/dat/src/flow/triage.rs#L17), `adopt_pr` (only OPEN PRs with a branch) [flow/triage.rs:119](../../crates/dat/src/flow/triage.rs#L119), `ensure_worktree` [flow/triage.rs:162](../../crates/dat/src/flow/triage.rs#L162), `planning` [flow/planning.rs:89](../../crates/dat/src/flow/planning.rs#L89). The branch name is `vcs_defaults.branch` rendered with `issue_key` ([profile/mod.rs:364](../../crates/dat/src/profile/mod.rs#L364)). A re-triage onto another repo drops the untouched worktree ([flow/triage.rs:28](../../crates/dat/src/flow/triage.rs#L28)). A failing setup gate fails the step only before the baseline has run (`baseline_ok` unset): then the environment itself is broken and a person must look. Once work has started, a red setup is the run's own doing (a bad manifest), so planning goes on and the gates, which rerun setup, hand it to the agents ([flow/triage.rs:222](../../crates/dat/src/flow/triage.rs#L222)). A failing baseline only sets `baseline_ok = false`. A replan does not restart from scratch: `done_chunks` (earlier plans' finished chunks plus the current plan's chunks before `chunk_idx`, [flow/chunks.rs:13](../../crates/dat/src/flow/chunks.rs#L13)) goes to the manager, which plans only the remaining work, and is kept in `Ctx.done_chunks` for the next replan and for `pr_writer` ([flow/planning.rs:105](../../crates/dat/src/flow/planning.rs#L105), [flow/planning.rs:148](../../crates/dat/src/flow/planning.rs#L148)).

### Chunk loop

```mermaid
stateDiagram-v2
  [*] --> start
  start --> write_tests: chunk tests not false
  start --> tests_approved: chunk tests false
  write_tests --> review_tests: tests red, or green for a refactor
  write_tests --> write_tests: retry with blocker finding, up to 2 more rounds
  review_tests --> tests_approved: test_reviewer approves or tiebreak
  tests_approved --> review_code: implement and green_fix
  review_code --> [*]: chunk_reviewer approves or tiebreak
```

`chunk` stores its position in `Ctx.chunk_step` and saves after each sub-step, so a restart resumes inside the chunk ([flow/chunks.rs:269-328](../../crates/dat/src/flow/chunks.rs#L269)). `chunk_base` (HEAD at chunk start) is the diff base for reviewers. Red check: a behaviour change must make the suite fail when the baseline was green; a refactor (`chunk.refactor`) must pass ([flow/chunks.rs:321-322](../../crates/dat/src/flow/chunks.rs#L321)). `implement` lets the implementer return `status: dispute`; `manager_tiebreak` decides and, if the reviewer side wins, `test_author` fixes the test first; two disputes fail the step ([flow/review_loop.rs:70](../../crates/dat/src/flow/review_loop.rs#L70)). `review_loop` runs up to 3 reviewer rounds; nits go to `findings` as `deferred` and never block; unresolved blocking findings go to `manager_tiebreak` ([flow/review_loop.rs:142](../../crates/dat/src/flow/review_loop.rs#L142)). Findings are routed by `route_findings` ([flow/review_loop.rs:27](../../crates/dat/src/flow/review_loop.rs#L27)): those the reviewer marks `fix_by: test_author` (a missing or wrong test, which the implementer can't edit) go to the test author, the rest to the author, both in the rounds and when the tiebreak sides with the reviewer ([flow/review_loop.rs:148](../../crates/dat/src/flow/review_loop.rs#L148)). After a tiebreak for the reviewer, the reviewer checks the applied instruction once; still blocking escalates ([flow/review_loop.rs:170](../../crates/dat/src/flow/review_loop.rs#L170)).

```mermaid
flowchart LR
  G0["green_fix attempt 0..3"] --> G1["run Green gate"]
  G1 --> G2{"all ok?"}
  G2 -- yes --> G3["done"]
  G2 -- no --> G4{"attempt == 3?"}
  G4 -- yes --> G5["error, ESCALATED"]
  G4 -- no --> G6["implementer with gate_failure"]
  G6 --> G7{"implementer disputes?"}
  G7 -- yes --> G8["test_author fixes the failure in the tests"] --> G0
  G7 -- no --> G0
```

`green_fix` [flow/review_loop.rs:85](../../crates/dat/src/flow/review_loop.rs#L85): the initial run plus up to `MAX_GATE_FIXES = 3` fix jobs. A failure in a test file the implementer can't edit (e.g. lint that only shows once the imported code exists) comes back as `status: dispute`; the test author then fixes it in the tests, keeping what they assert ([flow/review_loop.rs:104](../../crates/dat/src/flow/review_loop.rs#L104)).

### Self-review (CODE_REVIEW)

```mermaid
flowchart TD
  A["self_review"] --> B{"profile.review.self_review?"}
  B -- no --> Z["before_pr"]
  B -- yes --> C["head, diff, changed files since pushed_sha or base_sha, through the run's executor"]
  C --> D{"done or empty diff?"}
  D -- yes --> F
  D -- no --> E1["code_reviewer per lens, skip done ones by job_idx"]
  E1 --> E2["verifier per candidate, dedupe by same_claim, nits capped"]
  E2 --> F["after_self_review"]
  F --> G{"blocking findings and auto_fixes < 1?"}
  G -- yes --> H["feedback, PLANNING"]
  G -- no --> Z
```

[review/self_review.rs:6-101](../../crates/dat/src/review/self_review.rs#L6). Runs on workers too since af3c47e: every read goes through the executor first, so a failed RPC loses no state. A new HEAD resets the self-review but keeps `auto_fixes`. Kept findings stay in `Ctx.self_review` for the app's Code review tab.

### PR draft, CI and monitor (executor side effects)

```mermaid
sequenceDiagram
  participant F as flow/
  participant E as Executor
  participant G as git/ on this machine
  participant V as Vcs
  participant T as Tracker
  F->>E: rebase run commits onto fresh base or PR branch
  alt conflicts
    F-->>F: error, ESCALATED
  else gates fail after rebase
    F-->>F: PLANNING with feedback
  end
  F->>F: pr_writer agent, or lead output for light
  F->>E: squash since pushed_sha or base_sha
  F->>G: push branch, or push refs/dat/run/KEY for worker runs
  F->>V: create_pr, or update_pr, or keep continued PR
  F-->>F: CI_WAIT, next_check in 60 s
  F->>V: ci of pushed_sha (legacy runs fall back to head)
  alt failed
    F->>V: ci_log tail
    alt new failure with a readable log
      F-->>F: PLANNING with log, remember commit and execution
    else log unavailable or same failure already attempted
      F-->>F: CI_WAIT with one ci_failure inbox card, keep polling
    end
  end
  F->>V: update_pr not draft
  F->>T: comment once if comment_on_pr, not for CHAT runs
  F->>V: pr_comments marked seen
  F-->>F: inbox pr_ready, PR_MONITOR
  F->>V: pr_state and pr_comments every 600 s
```

`rebase` [flow/chunks.rs:455](../../crates/dat/src/flow/chunks.rs#L455), `pr_draft` [flow/pr.rs:51](../../crates/dat/src/flow/pr.rs#L51), `publish` [flow/remote_ops.rs:427](../../crates/dat/src/flow/remote_ops.rs#L427), `ci_wait` [flow/pr.rs:302](../../crates/dat/src/flow/pr.rs#L302), `pr_ready` [flow/pr.rs:463](../../crates/dat/src/flow/pr.rs#L463), `pr_monitor` [flow/pr.rs:491](../../crates/dat/src/flow/pr.rs#L491).

An unreadable CI log retains its retrieval error in the `ci_failure` card instead of sending
an agent to guess at source changes. DAT polls the published commit every 60 seconds and
automatically continues, closing the card, when CI passes. Paste the failed step's output
to start a repair, `retry` to fetch the status/log again, or `stop` to end the run. CI without a
result for 2 hours after the push (`CI_SLOW_SECS`) opens the same card once; `retry` waits again.
The last attempted commit/execution is persisted as `ctx.ci_fix`, so a restart does not
repeat the same repair. A known failure is never treated as absent CI after the 30-minute grace period.

Idempotency:
- `pushed_sha` records what the last push put on the branch; later rounds squash only commits after it, so pushed history is kept. A rebase clears it ([flow/remote_ops.rs:12](../../crates/dat/src/flow/remote_ops.rs#L12), [flow/pr.rs:84-86](../../crates/dat/src/flow/pr.rs#L84)).
- A known `ctx.pr` is updated, never re-created; a continued PR (`existing_pr`) keeps its description ([flow/pr.rs:99-107](../../crates/dat/src/flow/pr.rs#L99)).
- `pr_commented` stops a retry from posting the tracker comment twice ([flow/pr.rs:479-486](../../crates/dat/src/flow/pr.rs#L479)).
- `pr_seen` holds comment ids already handled; only new non-empty comments re-plan ([flow/pr.rs:516-525](../../crates/dat/src/flow/pr.rs#L516)).
- Push uses `--force-with-lease` ([git/push.rs:15](../../crates/dat/src/git/push.rs#L15)). A worker's fetched commit must contain the run's start before it is published ([flow/remote_ops.rs:462](../../crates/dat/src/flow/remote_ops.rs#L462)).
- PR is opened as draft only if the repo has UAT and `vcs_defaults.draft_until_uat` ([flow/pr.rs:82](../../crates/dat/src/flow/pr.rs#L82)).
- Local VCS: PR files under `data/local/prs/<repo>/`, CI always `Success`.

### Review state machine

Drawn from `handle` ([flow/step.rs:234](../../crates/dat/src/flow/step.rs#L234), [flow/step.rs:174-178](../../crates/dat/src/flow/step.rs#L174)) and `review/`. Errors go to `ESCALATED`, `NoQuota` to `WAITING_QUOTA`, an unavailable worker (in `REVIEW_CONTEXT` or `REVIEW_LOOP`) to `WAITING_HOST`, stop to `DONE` (not drawn).

```mermaid
stateDiagram-v2
  [*] --> DETECTED
  DETECTED --> REVIEW_CONTEXT
  REVIEW_CONTEXT --> DONE: PR not open
  REVIEW_CONTEXT --> REVIEW_LOOP: pass pinned, checked out detached, activated
  REVIEW_LOOP --> REVIEW_LOOP: next round
  REVIEW_LOOP --> MY_REVIEW: stop rule met, inbox pr_review
  REVIEW_LOOP --> DONE: PR closed
  MY_REVIEW --> MY_REVIEW: nothing submitted
  MY_REVIEW --> REVIEW_WATCH: posted or skipped
  MY_REVIEW --> DONE: PR closed
  MY_REVIEW --> REVIEW_CONTEXT: stale submission, PR moved
  REVIEW_WATCH --> REVIEW_WATCH: late submission posted
  REVIEW_WATCH --> REVIEW_WATCH: no new head
  REVIEW_WATCH --> REVIEW_CONTEXT: new head, incremental pass
  REVIEW_WATCH --> DONE: PR merged or declined
  ESCALATED --> DONE: PR closed or stop
  WAITING_QUOTA --> DONE: PR closed
  DONE --> [*]
```

`handle` checks `review_closed` first in `REVIEW_LOOP`, `MY_REVIEW`, `WAITING_QUOTA`, `ESCALATED` ([flow/step.rs:248-250](../../crates/dat/src/flow/step.rs#L248)). In `ESCALATED` any answer other than `stop` returns to `prev_state` (or `REVIEW_CONTEXT`) ([workflow.rs:295](../../crates/dat/src/workflow.rs#L295)). Incremental passes diff against `since` = last reviewed head when it is an ancestor of the new head, pinned by `fetch_pr` ([git/review_refs.rs:8](../../crates/dat/src/git/review_refs.rs#L8)). Reaching `DONE` writes a cleanup row in the same transaction (see Review pass and cleanup).

### Review rounds and stop rule

```mermaid
flowchart TD
  A["review_loop_rounds"] --> B{"stage == verify?"}
  B -- no --> C{"round == 0?"}
  C -- yes --> D["code_reviewer per lens, plus security if relevant"]
  C -- no --> E["gap_hunter with known, rejected, unread files"]
  D --> F["collect candidates and files_read from transcripts"]
  E --> F
  F --> G["stage = verify"] --> B
  B -- yes --> H["verify_round: verifier per candidate"]
  H --> I["unread = changed files nobody opened, round += 1"]
  I --> J{"stop_after"}
  J -- "round >= min and no new blockers and no unread" --> K["draft_ready, saturated false"]
  J -- "round >= max" --> L["draft_ready, saturated true"]
  J -- "else" --> C
```

`review_loop_rounds` [review/rounds.rs:6](../../crates/dat/src/review/rounds.rs#L6), `stop_after` [review/findings.rs:92](../../crates/dat/src/review/findings.rs#L92), `verify_round` [review/rounds.rs:194](../../crates/dat/src/review/rounds.rs#L194). A candidate is kept when the verifier says `real` and `relevant` and not `duplicate_of`; nits over `max_nits` are rejected with a reason. Only kept non-nit findings count as "new". Every verdict is written to `findings` as `draft` or `rejected`. Changed file order rotates each round. Light packages use `light_review` instead: one `code_reviewer` and/or `codex_reviewer` pass, dedupe, no verifier ([review/rounds.rs:129](../../crates/dat/src/review/rounds.rs#L129)).

Posting (`post_review`, [review/my_review.rs:165](../../crates/dat/src/review/my_review.rs#L165)): only when the submission's `head` is the pass's head and the PR has not moved, else `refuse_stale` ([review/my_review.rs:237](../../crates/dat/src/review/my_review.rs#L237)) posts nothing, carries my comments to the next draft and goes back to `MY_REVIEW` (same head) or `REVIEW_CONTEXT` (PR moved). Inline comments only, anchored to new-side lines of the snapshot's full diff (read on this machine) (file-level when the line is not in the diff, skipped when the file is not in the diff); team drafts get `review.comment_prefix`; `approve` / `request_changes` also set the review verdict. `pass_done` closes draft findings and watches every `PR_CHECK_SECS` ([review/my_review.rs:267](../../crates/dat/src/review/my_review.rs#L267)).

### Review pass and cleanup

```mermaid
sequenceDiagram
  participant R as review_context
  participant V as Vcs
  participant G as git/ on this machine
  participant D as state.db
  participant E as Executor on the run host
  R->>V: pr_info
  alt PR not open
    R-->>R: DONE
  end
  R->>G: ensure_source, then fetch_pr into refs/dat/KEY/GEN
  R->>D: save_ctx with review.pending and ctx.source
  R->>E: drop_stale_op, cancel and ack an op of the last pass
  R->>E: sync_code of head, merge base, since, workers only
  R->>E: finish_cleanups of this key on this host
  R->>E: prepare_review_checkout, detached at pinned head
  R->>V: ci of pinned head, tracker ticket
  R->>D: save REVIEW_LOOP with review_pass event, pending cleared
  R->>G: drop_review_refs below GEN
  Note over R,E: rounds read diffs from review_snapshot on this machine, agents read files in the checkout
  R->>D: on DONE, write_state adds a cleanup row in the same tx
  D->>E: run_cleanups every 60 s, cancel op, forget checkout
  D->>G: drop_review_refs, delete row, or back off up to 30 min
```

`review_context` [review/context.rs:7](../../crates/dat/src/review/context.rs#L7), `fetch_pr` [git/review_refs.rs:14](../../crates/dat/src/git/review_refs.rs#L14), `prepare_review_checkout` [flow/remote_ops.rs:186](../../crates/dat/src/flow/remote_ops.rs#L186), `snapshot` [review/mod.rs:194](../../crates/dat/src/review/mod.rs#L194), `cleanup_intent` [flow/cleanup.rs:74](../../crates/dat/src/flow/cleanup.rs#L74), `finish_cleanups` [flow/cleanup.rs:145](../../crates/dat/src/flow/cleanup.rs#L145). A retry finishes the same `pending` pass unless the PR head moved past it, then a new generation is pinned. A new run of a reused key first runs the key's pending cleanup on its host (waiting for its turn), so an old forget can never remove the new checkout. Issue runs keep their worktree at `DONE`; only reviews get cleanup rows. `dat worker rm` is refused while cleanup rows wait for that worker (`--drop-cleanup` forgets them, see [04-workers.md](04-workers.md)). The app's Code review pane reads the same pinned diff from `ctx.source` (worker issue runs: the last fetched-back checkpoint), see [06-desktop-app.md](06-desktop-app.md).

### Gates run

```mermaid
flowchart TD
  A["App::run_gate"] --> B["gate_spec"] --> C["Executor::gate"]
  C --> D["settle_worktree, build stack Target"]
  D --> E{"kind"}
  E -- Setup --> S["setup"]
  E -- Tests --> T["setup then test"]
  E -- Green --> G["setup then lint, typecheck, test, build"]
  S --> S1{"setup commands and stamp differs from marker?"}
  S1 -- no --> S2["skip"]
  S1 -- yes --> S3["setup_host on host, 900 s cap"]
  S3 --> S4["setup in container or box"]
  S4 --> S5["write marker on success"]
  G --> R{"stack repo?"}
  R -- yes --> R1["stack::exec in box"]
  R -- no --> R2["docker run gate container behind proxy"]
```

`gates::setup` [gates.rs:176](../../crates/dat/src/gates.rs#L176), `green` [gates.rs:210](../../crates/dat/src/gates.rs#L210), `run_cmd` [gates.rs:38](../../crates/dat/src/gates.rs#L38). Output given back to agents is the last 6000 bytes. The marker `<wt>.setup-done` holds the dependency stamp, so setup reruns when an agent edits a manifest. `LocalExecutor::gate` scrubs errors of mounted secret values ([executor/local.rs:323](../../crates/dat/src/executor/local.rs#L323)).

### Credential choice and quota wait

```mermaid
flowchart TD
  A["pool::select"] --> B["filter: kind matches codex flag, usable now, busy < cap"]
  B --> C["cap = 1 if reserve_for_human else max_concurrent"]
  C --> D{"sticky in normal free set?"}
  D -- yes --> E["sticky"]
  D -- no --> F{"any normal free?"}
  F -- yes --> G["most free slots, then least recently used"]
  F -- no --> H{"reserve free?"}
  H -- yes --> I["first reserve credential"]
  H -- no --> J["None, NoQuota, WAITING_QUOTA"]
```

`select` [pool.rs:21](../../crates/dat/src/pool.rs#L21). Stream signals update state through `apply` ([pool.rs:66](../../crates/dat/src/pool.rs#L66)): a `rate_limit_event` stores both window utilizations and reset times and sets `available`, `saturating` (any window at or over 0.9) or `exhausted` with `until`; an API error classified `Auth` marks `invalid` (never comes back on its own); a `Quota` error without a prior `exhausted` sets `until = now + 5 h`. `WAITING_QUOTA` is re-checked on every tick with `quota_available` (any credential, either kind) and returns to `prev_state` ([flow/step.rs:283](../../crates/dat/src/flow/step.rs#L283), [flow/step.rs:286](../../crates/dat/src/flow/step.rs#L286)). Per-job quota estimates for the app come from `dat_core::quota::per_job`.

### Tracker polling

Runs beside the loop (`poll_beside`), so a tracker or Git host that doesn't answer holds up no
step. Each call to one is given up as a lost connection after 45 s (`net::CALL_TIMEOUT`).

```mermaid
flowchart TD
  A["App::poll every 300 s, coding only"] --> B["tracker.search profile jql"]
  B --> C{"triggered by my comment with keyword?"}
  C -- no --> B
  C -- yes --> D{"key known?"}
  D -- no --> E["enqueue, DETECTED, event detected"]
  D -- "yes, same hash" --> B
  D -- "yes, new hash" --> F{"step running for key?"}
  F -- yes --> B
  F -- no --> G["ctx.issue updated, NEEDS_INFO becomes TRIAGE, event issue_updated"]
```

`poll` [flow/serve.rs:59](../../crates/dat/src/flow/serve.rs#L59). The hash covers summary, description and my comments only, so others' comments never re-trigger ([tracker.rs:58](../../crates/dat/src/tracker.rs#L58)). A known `DONE` run with a new hash only gets its ctx and hash refreshed; it is not re-enqueued (only `dat start` re-runs a finished key via `enqueue_with_package`). `poll_reviews` enqueues every new non-draft review request when `review.auto` is on ([review/watch.rs:63](../../crates/dat/src/review/watch.rs#L63)).

### Startup recovery and box reaping

```mermaid
flowchart TD
  A["App::serve start"] --> B["thaw_stranded_boxes"]
  B --> C["sweep_surviving_boxes: stop leftover gates once per process, sweep this root's boxes"]
  C --> D["stop_crashed_shells for local runs with a worktree"]
  D --> E["recover"]
  E --> E1["boxshell reap_leftovers"]
  E1 --> E2["docker rm -f this root's dat.job containers"]
  E2 --> E3["sweep expired MCP grants"]
  E3 --> E4["reset each local unfinished run's worktree to HEAD"]
  E4 --> F["reap_boxes every 60 s"]
  F --> F1["box_keep: local keys in gate states, worker keys per worker"]
  F1 --> F2["stack::reap locally, RemoteExecutor reap per worker, 60 s timeout"]
```

`recover` [flow/serve.rs:169](../../crates/dat/src/flow/serve.rs#L169), `reap_boxes` [flow/serve.rs:203](../../crates/dat/src/flow/serve.rs#L203), `box_keep` [flow/serve.rs:9](../../crates/dat/src/flow/serve.rs#L9). Worker runs are never reset here; their first step after a restart runs `settle_remote` ([flow/remote_ops.rs:254](../../crates/dat/src/flow/remote_ops.rs#L254)), see [04-workers.md](04-workers.md). Workers are asked to reap for 24 h after a run is `DONE`.

### Redaction

```mermaid
flowchart LR
  A["files: mounted into a box"] --> B["data/boxes/KEY/mounted.json"]
  B --> C["redact::secrets"]
  C --> D["keep filter, longest first, slash-escaped forms"]
  D --> E["stack::scrub on git and gate errors"]
  D --> F["boxshell LineRedactor on streamed output"]
  D --> G["redact_json on box events"]
  C -- "file unreadable" --> H["diagnostic withheld"]
```

`secrets` [redact.rs:14](../../crates/dat/src/redact.rs#L14), `LineRedactor` [redact.rs:133](../../crates/dat/src/redact.rs#L133), `stack::scrub` ([stack/files.rs:159](../../crates/dat/src/stack/files.rs#L159)). The orchestrator applies it at the executor boundary (`scrubbed`, [executor/local.rs:5](../../crates/dat/src/executor/local.rs#L5)) because git and gate errors name files and those errors end up in events (and in worker op results). `put_back` and `snapshot_tree` never quote file names in errors for the same reason.

## Data

SQLite `data/state.db` (schema in [crates/core/src/schema.rs](../../crates/core/src/schema.rs), opened by [db.rs:1](../../crates/dat/src/db.rs#L1); the app reads and writes it through [crates/api/src/db.rs](../../crates/api/src/db.rs)).

| Table | Columns used | Written by | Read by |
|---|---|---|---|
| `issues` | `key`, `repo`, `state`, `prev_state`, `content_hash`, `ctx` (JSON `Ctx`, incl. `host`, `host_choice`, `host_wait`, `worktree_intent`, `source`, `review.gen`/`pending`), `created_at`, `updated_at` | `enqueue*`, `App::save`, `save_ctx`, `poll`, `resolve_host`, `apply_move`, `host::upgrade_runs` | serve loop, CLI `status`/`tickets`, app `issues`/`issue_detail` |
| `events` | `seq`, `ts`, `team_id` (run key), `job_id`, `kind`, `json` | `db::event` everywhere (append-only) | app timeline and usage, `models_used`, `quota::load`, orphan and stop closing |
| `inbox` | `id`, `team_id`, `kind`, `title`, `body_json`, `state` (`open`/`answered`/`closed`), `answer_json` | `inbox_add` (id suffix on clash, `schema::insert_inbox_id`), `inbox_once`, app `submit_review`, `submit_drafts` | `waiting_for_me`, `waiting_host`, `my_review`, `take_reviews`, `pending_reviews`, app inbox |
| `findings` | `id`, `team_id`, `repo`, `source_role`, `json`, `verdict_real`, `verdict_relevant`, `verdict_severity`, `status` (`deferred`/`draft`/`rejected`/`closed`) | `defer_nits`, `verify_round`, `light_review`, `pass_done` | app findings view |
| `credentials` | `id`, `state`, `exhausted_until`, `window`, `five_hour`, `seven_day`, `last_used_at`, `*_reset`, `observed_at` | `save_cred_state` | `pool::select`, `dat creds`, app |
| `quota_samples` | `ts`, `credential_id`, `five_hour`, `seven_day`, `*_reset` | `save_cred_state` (one per fresh reading) | `quota::load`, app quota chart |
| `stop_requests` | `key` | `request_stop`, cleared on enqueue | `step_cancellable` |
| `move_requests` | `key`, `host`, `requested_at` | `db::request_move` (`dat move`, app); cleared on enqueue and stop | `apply_move` (consumes the row it read only) |
| `cleanup` | `key`, `gen`, `host`, `root`, `source`, `op`, `op_worker`, `created_at`, `tries`, `error`, `next_at` | `write_state` on a review's first `DONE`; `finish_cleanups` (delete or backoff) | `run_cleanups`, `review_context` (key reuse), `last_review_gen`, `dat worker rm` |
| `teams`, `jobs`, `seen` | created by the schema | nothing | nothing |

Common event kinds: `detected`, `placed` (`machine`, `reason`: `--on`, `repo default`, `profile default`, `upgrade`), `moved`, `move_refused`, `state`, `job_started`, `job_finished`, `job_lost`, `finalize`, `out_of_turns`, `failure_loop` (`role`, `pattern`, `times`; also listed in `job_finished.loops`), `fact_kept`, `fact_dismissed`, `gate`, `gate_started`, `inbox`, `inbox_answered`, `review`, `existing_pr`, `rebased`, `pr`, `ci`, `synced`, `refs_skipped`, `readonly_put_back`, `self_review`, `review_pass`, `review_round`, `review_posted`, `review_stale`, `review_ignored`, `pr_updated`, `issue_updated`, `box_down`, `box_teardown_failed`.

```mermaid
erDiagram
  issues ||--o{ events : "team_id = key"
  issues ||--o{ inbox : "team_id = key"
  issues ||--o{ findings : "team_id = key"
  issues ||--o| stop_requests : "key"
  issues ||--o| move_requests : "key"
  issues ||--o{ cleanup : "key"
  credentials ||--o{ quota_samples : "credential_id"
  issues {
    TEXT key PK
    TEXT state
    TEXT prev_state
    TEXT repo
    TEXT content_hash
    TEXT ctx
  }
  events {
    INTEGER seq PK
    INTEGER ts
    TEXT team_id
    TEXT job_id
    TEXT kind
    TEXT json
  }
  inbox {
    TEXT id PK
    TEXT team_id
    TEXT kind
    TEXT state
    TEXT answer_json
  }
  findings {
    TEXT id PK
    TEXT team_id
    TEXT status
    TEXT verdict_severity
  }
  credentials {
    TEXT id PK
    TEXT state
    INTEGER exhausted_until
  }
  quota_samples {
    INTEGER ts
    TEXT credential_id
  }
  stop_requests {
    TEXT key PK
  }
  move_requests {
    TEXT key PK
    TEXT host
    INTEGER requested_at
  }
  cleanup {
    TEXT key PK
    INTEGER gen PK
    TEXT host
    TEXT source
    TEXT op
    INTEGER next_at
  }
```

Inbox rows for MCP servers use `team_id = mcp:<server>` and are not tied to a run.

Files on disk (relative to the bundle root unless noted):

| Path | Purpose | Code |
|---|---|---|
| `data/state.db` | all state above | [main.rs:309](../../crates/dat/src/main.rs#L309) |
| `data/worktrees/<key>` | run worktree (issue track) or detached PR checkout (review track) | [executor/local.rs:72](../../crates/dat/src/executor/local.rs#L72), [flow/triage.rs:162](../../crates/dat/src/flow/triage.rs#L162) |
| `data/worktrees/<key>.gitdir` | git dir pin | [core/git.rs:11](../../crates/core/src/git.rs#L11) |
| `data/worktrees/<key>.setup-done` | dependency stamp of last good setup | [gates.rs:112](../../crates/dat/src/gates.rs#L112) |
| `data/jobs/<job_id>/` | `input.json`, `stream.jsonl` transcript (read by `files_read`) | [flow/job.rs:263](../../crates/dat/src/flow/job.rs#L263), [review/rounds.rs:63](../../crates/dat/src/review/rounds.rs#L63) |
| `data/jobs/<job_id>.box/box.sock`, `data/b/<8>/` | box shell socket dir (0700) | [executor/shell.rs:9](../../crates/dat/src/executor/shell.rs#L9) |
| `data/proxy/allow/<key>` | per-gate egress allowlist | [gates.rs:41](../../crates/dat/src/gates.rs#L41) |
| `data/boxes/<key>/mounted.json` | files a box mounted, for redaction | [stack/files.rs:180](../../crates/dat/src/stack/files.rs#L180) |
| `data/local/prs/<repo>/<id>.json`, `.html`, `.comments.yaml`, `.review.jsonl` | local VCS PRs | [vcs.rs:84](../../crates/dat/src/vcs.rs#L84) |
| `<tracker.local_dir>/<KEY>.yaml`, `<KEY>.comments.log` | local tracker | [tracker.rs:118](../../crates/dat/src/tracker.rs#L118) |
| `data/no-tracker` | placeholder tracker when automation is off or Jira fails | [main.rs:367](../../crates/dat/src/main.rs#L367) |
| `data/cache/jira-me` | cached Jira accountId (acli) | [tracker.rs:87](../../crates/dat/src/tracker.rs#L87) |
| source checkout `refs/dat/run/<key>` | worker run commits fetched back | [flow/remote_ops.rs:462](../../crates/dat/src/flow/remote_ops.rs#L462) |
| source checkout `refs/dat/<key>/<gen>/head`, `/base`, `/since` | review pass pins (older generations dropped on activation, all at cleanup) | [git/review_refs.rs:6](../../crates/dat/src/git/review_refs.rs#L6) |
| profile templates `pr_body.md`, `jira_comment.md` | PR body and tracker comment | [flow/pr.rs:113](../../crates/dat/src/flow/pr.rs#L113), [flow/pr.rs:474](../../crates/dat/src/flow/pr.rs#L474) |

## Limits and failure modes

| Limit | Value | Where | On hit |
|---|---|---|---|
| Serve tick | 5 s | [flow/serve.rs:335](../../crates/dat/src/flow/serve.rs#L335) | |
| Tracker and review poll | 300 s | [flow/mod.rs:75](../../crates/dat/src/flow/mod.rs#L75) | |
| Box reaper, MCP recheck | 60 s | [flow/serve.rs:298-328](../../crates/dat/src/flow/serve.rs#L298) | |
| Concurrent local jobs | `--max-jobs`, default 3 | [cli/mod.rs:77](../../crates/dat/src/cli/mod.rs#L77) | step waits for a permit |
| Planning rounds | 4 | [flow/mod.rs:72](../../crates/dat/src/flow/mod.rs#L72) | ESCALATED |
| Debate rounds | 2 (3 reviewer passes) | [flow/mod.rs:70](../../crates/dat/src/flow/mod.rs#L70) | manager_tiebreak, or ESCALATED for red tests and disputes |
| Gate fixes | 3 | [flow/mod.rs:71](../../crates/dat/src/flow/mod.rs#L71) | ESCALATED with gate output |
| Self-review auto fix | 1 per run | [review/self_review.rs:169](../../crates/dat/src/review/self_review.rs#L169) | findings wait for you |
| Review rounds | `min_rounds` 2, `max_rounds` 4 | [profile/mod.rs:173](../../crates/dat/src/profile/mod.rs#L173) | `saturated` flag in summary |
| Kept nits | `max_nits` 2 | [review/rounds.rs:241](../../crates/dat/src/review/rounds.rs#L241) | rejected "nit over the cap" |
| Transient job retries | 3, sleeping 30/60/90 s | [flow/job.rs:242](../../crates/dat/src/flow/job.rs#L242), [flow/job.rs:436](../../crates/dat/src/flow/job.rs#L436) | step error |
| Credential attempts per call | `creds.len() + 3` | [flow/job.rs:243](../../crates/dat/src/flow/job.rs#L243) | NoQuota |
| Finalize call | Read only, 2 turns | [flow/job.rs:144-151](../../crates/dat/src/flow/job.rs#L144) | |
| Box shell job timeout floor | 2700 s | [flow/gates.rs:31](../../crates/dat/src/flow/gates.rs#L31) | |
| CI poll / PR monitor | 60 s / 600 s | [flow/mod.rs:76-79](../../crates/dat/src/flow/mod.rs#L76) | |
| No CI reported | 1800 s | [flow/mod.rs:81](../../crates/dat/src/flow/mod.rs#L81) | continue to UAT |
| Host setup | 900 s | [gates.rs:154](../../crates/dat/src/gates.rs#L154) | gate fails "timed out" |
| Gate container | 4g RAM, 2 CPUs, 2g /tmp | [gates.rs:56-57](../../crates/dat/src/gates.rs#L56) | |
| Gate output to agents | last 6000 bytes | [gates.rs:11](../../crates/dat/src/gates.rs#L11) | |
| Source fetch | every 600 s max, 120 s timeout | [git/mod.rs:62](../../crates/dat/src/git/mod.rs#L62) | stale refs kept |
| Saturation | 0.9 utilization | [pool.rs:8](../../crates/dat/src/pool.rs#L8) | credential skipped until reset |
| Quota error fallback | 5 h | [pool.rs:9](../../crates/dat/src/pool.rs#L9) | |
| Tracker search | 100 issues | [tracker.rs:133](../../crates/dat/src/tracker.rs#L133) | |
| Provider list pages | 100 per page, 1000 pages | [hosted_vcs.rs:141](../../crates/dat/src/hosted_vcs.rs#L141) | error |
| Hosted HTTP timeout | 45 s | [hosted_vcs.rs:67](../../crates/dat/src/hosted_vcs.rs#L67) | step error |
| Review request fan-out | 12 repos at once | [review/requests.rs:8](../../crates/dat/src/review/requests.rs#L8) | |
| Worker run key | 64 chars, `[A-Za-z0-9_-]` | [flow/hosts.rs:97](../../crates/dat/src/flow/hosts.rs#L97) | refused at start |
| SQLite busy timeout | 5000 ms | [db.rs:13](../../crates/dat/src/db.rs#L13) | |
| Host probe | one handshake within 10 s, at most every 60 s while waiting | [flow/mod.rs:83-84](../../crates/dat/src/flow/mod.rs#L83) | `WAITING_HOST` |
| Worker images check | 15 s | [flow/hosts.rs:10](../../crates/dat/src/flow/hosts.rs#L10) | `WAITING_HOST` |
| Host wait before inbox | `host_wait` 15 min | [profile/mod.rs:124](../../crates/dat/src/profile/mod.rs#L124) | inbox `host_wait` card, run keeps waiting |
| Cleanup pass | every 60 s, 60 s per row from the loop | [flow/cleanup.rs:176](../../crates/dat/src/flow/cleanup.rs#L176) | row backs off |
| Cleanup backoff | 1, 2, 4 … 30 min | [flow/cleanup.rs:195](../../crates/dat/src/flow/cleanup.rs#L195) | retried |
| Inbox id clash | 100 suffixes per second | [schema.rs](../../crates/core/src/schema.rs) | `inbox_add` error |

Escalation paths (all through `step`'s error arm, [flow/step.rs:144-157](../../crates/dat/src/flow/step.rs#L144)): agent `status: blocked`, agent failure or timeout, out of turns in the team pipeline, MCP server down or needing login (also a deduplicated `mcp_down`/`mcp_login` inbox item), rebase conflicts, worker refusals (`setup_host` on a worker, bad run key, unknown worker, worker protocol mismatch), a writable role on a PR review, any VCS/tracker/git error. Not escalations: an unreachable, draining, changed-in-settings or stale-image worker (and `WorkerLost`) go to `WAITING_HOST`. Answer `retry` (back to `prev_state`), `stop` (`DONE`), or free text (manager feedback, `PLANNING`; or `TRIAGE` when nothing was built yet).

Other failure behaviour:
- Tracker connect failure at serve start pauses the issue track (local placeholder tracker) but reviews still run ([main.rs:368-374](../../crates/dat/src/main.rs#L368)).
- A crash mid-job leaves uncommitted work; `recover` resets local worktrees to HEAD and removes this root's job containers; `close_orphan_jobs` closes their events.
- A stop cancels the step future (and its containers), writes `job_finished` "stopped by user" for open jobs, and saves `DONE` ([flow/step.rs:59-121](../../crates/dat/src/flow/step.rs#L59)).
- A failed box teardown is retried with backoff; the event is written only when the error changes ([flow/serve.rs:222-226](../../crates/dat/src/flow/serve.rs#L222)).
- A review submission made on an older head, or while the PR moved, is never posted (`review_stale` event, comments carried). A forge outage while posting keeps the submission open for the retry.
- `prepare_worktree` that never answers leaves `worktree_intent` set: the run counts as having work on that machine (cannot move) until a retry settles it.
- A read-only path that could not be put back at box shell close fails the job and resets the worktree ([executor/shell.rs:58](../../crates/dat/src/executor/shell.rs#L58)).

## Tests

All unit tests are `#[cfg(test)]` modules inside the source files or beside them in a module directory:

| File | Covers |
|---|---|
| `crates/dat/src/flow/tests/` | input digest, read-only base and put-back, recover filter, `needs_box`, `worker_free`, reaper flag, box shell timeout, `hosts_json`, `start_run` host choice and settings-lock order, default placement (repo known, repo changed, draining, down, escalates once), `dat move` (applied, refused, concurrent request, from an op's worker, ends a wait), `WAITING_HOST` wait and resume, worker image checks, `worktree_intent` after a lost prepare, review passes (pinned then detached, retry finishes the same pass, moved PR gets a new generation, force push, beyond worker depth, posting and watching without the worker), stale and failed posting keeps my review, cleanup rows and key reuse, self-review on a worker, disabled app packages, local review wait, stop cancelling a step, worker op resume/loss/restart, refs sync, publish ancestry check |
| `crates/dat/src/host.rs` | `set_host` as the only writer of `worker`, `upgrade_runs` once per run, bad ctx never breaks `db::open` and takes no write lock |
| `crates/dat/src/review_snapshot.rs` | snapshot equals a checkout's triple-dot diff (also bare clone and no origin), source before old worktree |
| `crates/dat/src/review/tests.rs` | `ticket_key`, diff anchors, transcript coverage, stop rule, ignored files and security hints |
| `crates/dat/src/pool.rs` | selection rules, window helpers, signal application, transient classification |
| `crates/dat/src/db.rs` | `inbox_once` dedupe and same-second reopen, orphan job closing |
| `crates/dat/src/executor/tests.rs` | git op serialization, local worktree git, worker mode filter drivers, job spec with shell, socket dir privacy, failed restore resets, scrubbed git errors |
| `crates/dat/src/gates.rs` | report exit code, hardened host setup git, gate start events, setup rerun on manifest change |
| `crates/dat/src/git/tests/` | put-back, merge base, diff drivers off, `fetch_pr` generations (also without an origin, ref names only), detached prepare, review key and ref dropping, rebase, pin trust and migration, branch name checks, `branch_tips` |
| `crates/dat/src/tracker.rs`, `vcs.rs`, `hosted_vcs.rs`, `redact.rs`, `app_packages.rs` | trigger and hash, ADF, local PRs, CI aggregation, GitHub/GitLab requests against a local HTTP fixture, redaction rules |
| `crates/core/src/quota.rs`, `crates/core/src/git.rs`, `crates/core/src/schema.rs` | quota split, pinned git command, `range_diff_cmd` commit ids only, inbox id suffixes |
| `crates/api/src/db.rs`, `crates/api/src/review.rs` | app-side reads of the same schema; Code review pane diff scope (`worktree`, `pr` pinned pass, `checkpoint`) |
| `crates/dat/tests/worker_cli.rs` | worker daemon CLI (see [04-workers.md](04-workers.md)) |

Run:

```sh
cargo test -p dat            # orchestrator
cargo test -p dat flow::     # one module
cargo test -p dat-core -p dat-api
```

Some executor tests skip themselves without Docker. For an end-to-end check of both tracks on the local sandbox (local tracker, local VCS, Haiku), use the `dat-sandbox-e2e` skill in `.claude/skills/`.

## Doc drift

- `docs/HOW_IT_WORKS.md` and `docs/ARCHITECTURE.md` §3 draw `CODE_REVIEW --> VERIFY --> LOCAL_REVIEW`. In code `CODE_REVIEW` goes straight to `LOCAL_REVIEW` or `PR_DRAFT` (`before_pr`); nothing transitions into `VERIFY`, it is only handled.
- ARCHITECTURE §3/§3.2 describe UAT (testing URL resolution, readiness probe, UAT findings back to `PLANNING`). In code `UAT` immediately becomes `PR_READY` ([flow/step.rs:276](../../crates/dat/src/flow/step.rs#L276)).
- HOW_IT_WORKS says the host "pushes and opens a draft PR". It is a draft only when the repo has UAT and `draft_until_uat` is on; otherwise a normal PR.
- ARCHITECTURE §7: the PR poller "Haiku classifies each comment" and both pollers keep cursors in `seen`. In code every new non-empty PR comment re-plans (`ponytail` note at [flow/pr.rs:510](../../crates/dat/src/flow/pr.rs#L510)), comment ids are kept in `Ctx.pr_seen`, and `seen`, `teams` and `jobs` tables are never used. ARCHITECTURE §6's `credentials` columns (`kind`, `label`, `max_concurrent`, `reserve_for_human`) are not in the schema; those come from config.
- ARCHITECTURE §3 "big ticket": "> 3 chunks, touches > 1 repo, changes DB schema / public API". Code checks `plan.size == "big"`, `chunks > plan_review.max_chunks`, or the configured label ([flow/chunks.rs:134](../../crates/dat/src/flow/chunks.rs#L134)).
- `flow/` module doc says "Code review, QA, UAT: later phases"; `CODE_REVIEW` (self-review) is implemented.
- ARCHITECTURE §6 schema (updated by af3c47e) lists `cleanup` but not `move_requests`, labels `cleanup` "(§3.5)" where the design is run host spec §5.6, and its inbox kinds lack `host_wait`, `pr_review` and `review`.
