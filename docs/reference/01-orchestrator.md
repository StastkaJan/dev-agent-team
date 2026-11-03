# Orchestrator core (`dat serve`)

The `dat` CLI entry point and the long-running `dat serve` loop that moves every run (ticket to PR, or PR review) through its state machine, one step at a time, in Rust code.

## High level

`dat serve` is the only process that does the work. Every 5 seconds it looks at every run in `data/state.db` that is not `DONE` and starts one *step* for each run that is not already stepping. A step loads the run's state and context JSON, does whatever that state needs (call an agent, run gates, push, open a PR, poll CI), and saves the next state. Every 5 minutes it also polls the issue tracker for trigger comments and, if `review.auto` is on, the PR hosts for review requests.

Agents never decide transitions. An agent job returns structured JSON, and code in `flow.rs` / `review.rs` reads it and picks the next state. Loops have hard caps; a cap, an error, or a blocked agent sends the run to `ESCALATED` with an inbox item. Running out of subscription quota sends it to `WAITING_QUOTA`, which resumes on its own.

All git that touches a run's worktree, all gates and all agent jobs go through an `Executor`: this machine (`LocalExecutor`) or a LAN worker (`RemoteExecutor`, see [04-workers.md](04-workers.md)). Push, PR calls, tracker calls and the DB always stay on this machine.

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
- **Track**: issue track (`Ctx.review` is `None`, `flow.rs`) or review track (`Ctx.review` is set, `review.rs`).
- **State**: `IssueState` enum in `crates/core/src/model.rs`, stored as SCREAMING_SNAKE text.
- **Ctx**: the run's whole working memory, serialized to `issues.ctx` (JSON). Saved after every job so a restart resumes mid-step.
- **Step**: one call of `App::step` for one run. At most one step per run at a time (`App.active`).
- **Job**: one agent container run. Id `<key>-<role>-<8 random chars>`. Bracketed by `job_started` / `job_finished` events.
- **Checkpoint**: HEAD before a writing job. On a failed or quota-interrupted job the worktree is reset to it; on success the work is committed as `wip(<role>): <summary>`.
- **Gate**: a deterministic check from repos.yaml `commands` (`setup_host`, `setup`, `lint`, `typecheck`, `test`, `build`), run in a container or a stack box.
- **Package**: workflow bundle chosen at start (`Ctx.package`). Engine `team` runs the full role pipeline; `single_agent` ("light") runs one `lead` per phase.
- **App packages**: per-profile features `coding`, `reviews`, `chat`. Runs of a disabled feature are left untouched.
- **Inbox item**: row in `inbox` waiting for you: `needs_info`, `plan_review`, `local_review`, `escalation`, `pr_ready`, `pr_review`, `review` (submitted from the app), `mcp_down`, `mcp_login`.
- **Credential / pool**: Claude subscriptions (or Codex keys) with per-credential quota state in `credentials`; `pool::select` picks one per job.
- **Sticky credential**: `Ctx.sticky`, the credential of the run's last successful job; preferred while it has room.
- **Op**: worker runs only. A random id for one agent job on a worker, saved in `Ctx.remote_op` before the job starts so a restarted serve can follow it.

## Components

```mermaid
flowchart TB
  subgraph CLI["main.rs"]
    Main["Cli / Cmd dispatch"]
    ServeLoop["Cmd::Serve reload loop"]
    RunCmd["Cmd::Run one-off job"]
  end
  subgraph Flow["flow.rs (App)"]
    Serve["App::serve tick loop"]
    Step["step_cancellable / step / handle"]
    Agent["agent_job"]
    Issue["triage, planning, chunks, pr_draft, ci_wait, pr_monitor"]
    Poll["poll"]
    Reap["recover, reap_boxes, sweeps"]
  end
  subgraph Review["review.rs"]
    RevStates["review_context, review_loop_rounds, verify_round, my_review, review_watch"]
    Self["self_review (CODE_REVIEW)"]
    PollRev["poll_reviews / all_requests"]
  end
  subgraph Exec["executor.rs"]
    Trait["trait Executor"]
    Local["LocalExecutor"]
  end
  subgraph Low["support"]
    Gates["gates.rs"]
    Git["git.rs + core/git.rs"]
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
  Runner["runner.rs (02-agent-runtime.md)"]
  Stack["stack.rs / boxshell (03-stacks-and-boxes.md)"]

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
```

## Module reference

### crates/dat/src/main.rs

Clap CLI (`Cli`, `Cmd` and sub-enums) and dispatch. Resolves the bundle root, opens the DB, and for `serve` builds an `App` and restarts it whenever it returns (settings reload).

- `Cmd` enum: [crates/dat/src/main.rs:47](../../crates/dat/src/main.rs#L47). `Serve { max_jobs = 3, model }` at [:102](../../crates/dat/src/main.rs#L102).
- Root resolution: `--root`/`DAT_ROOT`, installed root, cwd if it has `profiles/default/profile.yaml`, else an ancestor of the binary: [:422-428](../../crates/dat/src/main.rs#L422). Worker-side commands (`worker daemon|rpc|relay|setup-image`) return before this and need no bundle: [:409-458](../../crates/dat/src/main.rs#L409).
- DB opened at `data/state.db`: [:499](../../crates/dat/src/main.rs#L499).
- Serve loop: [:520-561](../../crates/dat/src/main.rs#L520). Each pass reloads the profile; if `coding` or `reviews` is enabled it requires isolated gateways, loads agents and credentials, and connects the tracker (falls back to `Tracker::Local { dir: data/no-tracker }` and prints "issue track paused" on failure). Closes orphan jobs (`db::close_orphan_jobs`), then `Arc<App>::serve()`.
- `Cmd::Start` [:673](../../crates/dat/src/main.rs#L673): `flow::start_manual` or `flow::start_on` (`--on <worker>`).
- `Cmd::StartChat` [:688](../../crates/dat/src/main.rs#L688): reads the conversation from stdin, builds an `Issue` with key `CHAT-<now>`, `enqueue_with_package(..., "chat", ...)`.
- `Cmd::Review` [:709](../../crates/dat/src/main.rs#L709): `vcs.pr_info` then `review::enqueue_review_with_package`.
- `Cmd::Stop` [:669](../../crates/dat/src/main.rs#L669): `db::request_stop`.
- `Cmd::Answer` [:820](../../crates/dat/src/main.rs#L820): marks an open inbox row answered (same effect as the app's `Host::answer`).
- `Cmd::Creds` [:830](../../crates/dat/src/main.rs#L830): prints quota per credential; `--refresh` probes each with a tiny call.
- `Cmd::Run` [:888-981](../../crates/dat/src/main.rs#L888): one job outside the state machine, same credential auto-switch (up to `creds.len()` tries, Quota/Auth switches).
- `Cmd::Status` [:718](../../crates/dat/src/main.rs#L718), `Tickets` [:562](../../crates/dat/src/main.rs#L562), `Ticket` [:584](../../crates/dat/src/main.rs#L584), `Inbox` [:811](../../crates/dat/src/main.rs#L811). Other commands are covered on other pages.

### crates/dat/src/flow.rs

The issue-track state machine, the `dat serve` tick loop, job execution with credential selection and checkpoints, worker run settling, startup recovery and box reaping. `App` is shared by `review.rs`.

- Caps: `MAX_DEBATE_ROUNDS = 2`, `MAX_GATE_FIXES = 3`, `MAX_PLANNING_ROUNDS = 4`, `POLL_SECS = 300`, `CI_CHECK_SECS = 60`, `PR_CHECK_SECS = 600`, `NO_CI_AFTER_SECS = 1800`, `CHAT_PREFIX = "CHAT-"`: [crates/dat/src/flow.rs:22-31](../../crates/dat/src/flow.rs#L22).
- Error markers: `NoQuota` [:35](../../crates/dat/src/flow.rs#L35), `McpUnavailable` [:45](../../crates/dat/src/flow.rs#L45), `OutOfTurns` [:55](../../crates/dat/src/flow.rs#L55).
- `Ctx` [:65](../../crates/dat/src/flow.rs#L65), `RemoteOp` [:116](../../crates/dat/src/flow.rs#L116), `input_digest` (FNV-1a of input minus `failing`/`gate_failure`) [:133](../../crates/dat/src/flow.rs#L133).
- `App` [:142](../../crates/dat/src/flow.rs#L142): `conn: Mutex<Connection>`, `running` (jobs per credential), `sem` (`--max-jobs`), `active` (keys being stepped), `reaping`, `remotes` (one `RemoteExecutor` per worker), `settled`.
- `RunningCredential` drop guard decrements `running` [:161](../../crates/dat/src/flow.rs#L161).
- `needs_box(state)`: `Planning | Chunks | CodeReview | Verify` [:186](../../crates/dat/src/flow.rs#L186).
- Enqueue: `enqueue_with_package` [:222](../../crates/dat/src/flow.rs#L222) (new or `DONE` key becomes `DETECTED`, else error "already with the team"); `start_manual` (IMMEDIATE transaction) [:245](../../crates/dat/src/flow.rs#L245); `start_on` under the settings lock [:261](../../crates/dat/src/flow.rs#L261); `check_worker` [:269](../../crates/dat/src/flow.rs#L269); `check_run_key` (`MAX_WORKER_KEY = 64`, `[A-Za-z0-9_-]`) [:282](../../crates/dat/src/flow.rs#L282); `pin_worker` [:290](../../crates/dat/src/flow.rs#L290); `check_remote_repo` (no `setup_host` on workers) [:302](../../crates/dat/src/flow.rs#L302).
- Persistence: `load` [:361](../../crates/dat/src/flow.rs#L361), `save` (writes state, `prev_state`, ctx, a `state` event, and closes stale open inbox items of the run) [:370](../../crates/dat/src/flow.rs#L370), `save_ctx` [:389](../../crates/dat/src/flow.rs#L389), `inbox_add` [:396](../../crates/dat/src/flow.rs#L396), `inbox_answer` [:411](../../crates/dat/src/flow.rs#L411), `models_used` [:424](../../crates/dat/src/flow.rs#L424), `quota_used` [:443](../../crates/dat/src/flow.rs#L443).
- Jobs: `agent` [:463](../../crates/dat/src/flow.rs#L463), `agent_job` [:469](../../crates/dat/src/flow.rs#L469), `mcp_prepare` [:732](../../crates/dat/src/flow.rs#L732), `mcp_recheck` [:761](../../crates/dat/src/flow.rs#L761).
- Step machinery: `take_reviews` [:786](../../crates/dat/src/flow.rs#L786), `step_cancellable` [:801](../../crates/dat/src/flow.rs#L801), `step` [:841](../../crates/dat/src/flow.rs#L841), `handle` (the state dispatch `match`) [:901](../../crates/dat/src/flow.rs#L901), `is_light` [:941](../../crates/dat/src/flow.rs#L941).
- Issue states: `light_work` [:946](../../crates/dat/src/flow.rs#L946), `before_pr` [:993](../../crates/dat/src/flow.rs#L993), `quota_available` [:1003](../../crates/dat/src/flow.rs#L1003), `waiting_for_me` [:1011](../../crates/dat/src/flow.rs#L1011), `triage` [:1056](../../crates/dat/src/flow.rs#L1056), `adopt_pr` [:1095](../../crates/dat/src/flow.rs#L1095), `untouched` [:1127](../../crates/dat/src/flow.rs#L1127), `ensure_worktree` [:1137](../../crates/dat/src/flow.rs#L1137), `planning` [:1181](../../crates/dat/src/flow.rs#L1181), `chunks` [:1218](../../crates/dat/src/flow.rs#L1218), `chunk` [:1567](../../crates/dat/src/flow.rs#L1567), `implement` [:1628](../../crates/dat/src/flow.rs#L1628), `green_fix` [:1650](../../crates/dat/src/flow.rs#L1650), `defer_nits` [:1666](../../crates/dat/src/flow.rs#L1666), `review_loop` [:1681](../../crates/dat/src/flow.rs#L1681), `rebase` [:1720](../../crates/dat/src/flow.rs#L1720), `pr_draft` [:1757](../../crates/dat/src/flow.rs#L1757), `ci_wait` [:1808](../../crates/dat/src/flow.rs#L1808), `pr_ready` [:1838](../../crates/dat/src/flow.rs#L1838), `pr_monitor` [:1862](../../crates/dat/src/flow.rs#L1862).
- Executor glue: `executor` [:1231](../../crates/dat/src/flow.rs#L1231), `remote` [:1238](../../crates/dat/src/flow.rs#L1238), `box_shell` (raises job timeout to at least 2700 s when a shell is granted) [:1255](../../crates/dat/src/flow.rs#L1255), `gate_spec` [:1279](../../crates/dat/src/flow.rs#L1279), `run_gate` [:1301](../../crates/dat/src/flow.rs#L1301), `readonly_base` [:1317](../../crates/dat/src/flow.rs#L1317), `put_back_readonly` [:1333](../../crates/dat/src/flow.rs#L1333), `sweep_box` [:1345](../../crates/dat/src/flow.rs#L1345), `checkpoint` [:1450](../../crates/dat/src/flow.rs#L1450), `publish` [:1536](../../crates/dat/src/flow.rs#L1536).
- Worker settling: `forget_op` [:1355](../../crates/dat/src/flow.rs#L1355), `discard_work` [:1368](../../crates/dat/src/flow.rs#L1368), `settle_op` [:1381](../../crates/dat/src/flow.rs#L1381), `settle_remote` [:1414](../../crates/dat/src/flow.rs#L1414), `fetch_back` [:1456](../../crates/dat/src/flow.rs#L1456), `start_point` [:1477](../../crates/dat/src/flow.rs#L1477), `sync_refs` [:1504](../../crates/dat/src/flow.rs#L1504). Details in [04-workers.md](04-workers.md).
- Loop and housekeeping: `poll` [:1890](../../crates/dat/src/flow.rs#L1890), `sweep_surviving_boxes` [:1924](../../crates/dat/src/flow.rs#L1924), `thaw_stranded_boxes` [:1960](../../crates/dat/src/flow.rs#L1960), `stop_crashed_shells` [:1971](../../crates/dat/src/flow.rs#L1971), `recover` [:1993](../../crates/dat/src/flow.rs#L1993), `reap_boxes` [:2027](../../crates/dat/src/flow.rs#L2027), `serve` [:2075](../../crates/dat/src/flow.rs#L2075), `box_keep` (`REAP_ASK_SECS = 86400`) [:311-338](../../crates/dat/src/flow.rs#L311), `jobs_to_recover` [:2157](../../crates/dat/src/flow.rs#L2157).

Invariants:
- HEAD of a run's worktree is always the last finished job's commit; uncommitted work belongs to a job that did not finish and is discarded on recovery.
- `planning_rounds` is incremented and saved before the lead/manager call, so restarts cannot reset the cap ([:951](../../crates/dat/src/flow.rs#L951), [:1182](../../crates/dat/src/flow.rs#L1182)).
- For worker runs at most one op per run is live; the op is saved in ctx before the job starts and forgotten (then acked) only after its `job_finished` is written.

### crates/dat/src/review.rs

Review track for someone else's PR, plus the team's own pre-PR self-review (`CODE_REVIEW`). Also review-request polling.

- Lenses: `LENSES` (`correctness`, `blast_radius`, `ticket_fit`, `simplicity`) [crates/dat/src/review.rs:18](../../crates/dat/src/review.rs#L18); `SECURITY` lens added when `security_relevant(diff)` [:31](../../crates/dat/src/review.rs#L31), [:156](../../crates/dat/src/review.rs#L156).
- `Review` (stored in `Ctx.review`) [:36](../../crates/dat/src/review.rs#L36); `SelfReview` (in `Ctx.self_review`) [:217](../../crates/dat/src/review.rs#L217).
- `review_key` = `<repo>-pr<id>` [:65](../../crates/dat/src/review.rs#L65); `enqueue_review_with_package` [:74](../../crates/dat/src/review.rs#L74).
- Pure helpers: `ticket_key` [:102](../../crates/dat/src/review.rs#L102), `ignored` (lockfiles, `.min.`, `.map`, `.snap`, `dist/`) [:125](../../crates/dat/src/review.rs#L125), `new_side_lines` [:136](../../crates/dat/src/review.rs#L136), `files_read` (Read tool calls in a transcript) [:172](../../crates/dat/src/review.rs#L172), `stop_after` [:188](../../crates/dat/src/review.rs#L188), `same_claim` [:199](../../crates/dat/src/review.rs#L199).
- States: `self_review` [:232](../../crates/dat/src/review.rs#L232), `after_self_review` [:327](../../crates/dat/src/review.rs#L327), `review_closed` [:358](../../crates/dat/src/review.rs#L358), `review_context` [:372](../../crates/dat/src/review.rs#L372), `review_loop_rounds` [:427](../../crates/dat/src/review.rs#L427), `light_review` [:500](../../crates/dat/src/review.rs#L500), `verify_round` [:566](../../crates/dat/src/review.rs#L566), `draft_ready` [:640](../../crates/dat/src/review.rs#L640), `my_review` [:669](../../crates/dat/src/review.rs#L669), `post_reviews` [:691](../../crates/dat/src/review.rs#L691), `post_review` [:708](../../crates/dat/src/review.rs#L708), `pass_done` [:743](../../crates/dat/src/review.rs#L743), `review_watch` [:757](../../crates/dat/src/review.rs#L757).
- Polling: `poll_reviews` (only with `review.auto`) [:786](../../crates/dat/src/review.rs#L786), `all_requests` (12 concurrent, one `me()` per `vcs:api_url`, drafts dropped) [:809](../../crates/dat/src/review.rs#L809), `list_requests` [:857](../../crates/dat/src/review.rs#L857).

Invariants: nothing is posted to the VCS until you submit (`my_review` / `review_watch` via `take_reviews`). Posted comments are recorded one by one in `Review.posted`, so a resumed post skips them ([:728](../../crates/dat/src/review.rs#L728)). Profile defaults: `min_rounds 2`, `max_rounds 4`, `max_nits 2`, `self_review true`, `auto false` ([crates/dat/src/profile.rs:187](../../crates/dat/src/profile.rs#L187)).

### crates/dat/src/db.rs

SQLite open and small helpers. Schema text lives in `crates/core/src/schema.rs`.

- `open`: WAL, `busy_timeout=5000`, runs `SCHEMA`, adds late columns [crates/dat/src/db.rs:8](../../crates/dat/src/db.rs#L8).
- `now` (unix seconds) [:23](../../crates/dat/src/db.rs#L23), `event` [:30](../../crates/dat/src/db.rs#L30).
- `close_orphan_jobs` writes `job_finished` with `interrupted: dat serve stopped` for every unmatched `job_started` [:46](../../crates/dat/src/db.rs#L46).
- `request_stop` inserts into `stop_requests` unless the run is `DONE` [:57](../../crates/dat/src/db.rs#L57).
- `CredState` [:66](../../crates/dat/src/db.rs#L66), `cred_state` (missing row = `available`) [:81](../../crates/dat/src/db.rs#L81), `save_cred_state` (also one `quota_samples` row per fresh reading) [:107](../../crates/dat/src/db.rs#L107).
- `inbox_once` / `inbox_close` (dedupe by `(team_id, kind)` open item) [:129](../../crates/dat/src/db.rs#L129), [:139](../../crates/dat/src/db.rs#L139).

### crates/dat/src/executor.rs

The `Executor` trait: every operation on a run's machine (worktree, agent job, gates, git, boxes). `LocalExecutor` is this machine.

- Constants: `DEFAULT_HISTORY_DEPTH = 20`, `REFS_DEPTH = 1`, `MAX_REF_BRANCHES = 1000` [crates/dat/src/executor.rs:24-30](../../crates/dat/src/executor.rs#L24); `MAX_SOCKET_PATH = 107` [:266](../../crates/dat/src/executor.rs#L266).
- Specs: `JobSpec` (serializable; `mcp` skipped so it never leaves this machine) [:36](../../crates/dat/src/executor.rs#L36), `GateSpec` [:64](../../crates/dat/src/executor.rs#L64), `ShippedFile` [:80](../../crates/dat/src/executor.rs#L80), `GateKind { Setup, Tests, Green }` [:93](../../crates/dat/src/executor.rs#L93), `GitOp` [:102](../../crates/dat/src/executor.rs#L102), `WorktreeSpec` [:142](../../crates/dat/src/executor.rs#L142), `SyncSpec` [:154](../../crates/dat/src/executor.rs#L154), `FetchSpec` [:175](../../crates/dat/src/executor.rs#L175), `Reaped` [:185](../../crates/dat/src/executor.rs#L185).
- `trait Executor` [:190](../../crates/dat/src/executor.rs#L190); typed git helpers on `dyn Executor` (`head`, `diff`, `commit_all`, `snapshot_tree`, `put_back`, `reset_to`, `rebase`, `squash`) [:223-263](../../crates/dat/src/executor.rs#L223).
- `box_socket_dir` (0700 dir `data/jobs/<job>.box`, fallback `data/b/<8>`) [:271](../../crates/dat/src/executor.rs#L271), `event_sink` [:289](../../crates/dat/src/executor.rs#L289), `BoxShell` / `close_shell` [:297](../../crates/dat/src/executor.rs#L297), [:326](../../crates/dat/src/executor.rs#L326).
- `scrubbed`: every git and gate error leaves the executor through `stack::scrub` [:339](../../crates/dat/src/executor.rs#L339).
- `LocalExecutor` [:365](../../crates/dat/src/executor.rs#L365): `run_agent` (ensure network, settle worktree, open box shell, `runner::run_with`, close shell) [:437](../../crates/dat/src/executor.rs#L437); `prepare_worktree` at `data/worktrees/<key>` [:483](../../crates/dat/src/executor.rs#L483); `restart` removes the setup marker [:499](../../crates/dat/src/executor.rs#L499); `forget` tears down box and worktree [:509](../../crates/dat/src/executor.rs#L509); `resume_job` always fails locally ("did not survive the restart") [:529](../../crates/dat/src/executor.rs#L529); `gate` [:537](../../crates/dat/src/executor.rs#L537); `git` settles first [:552](../../crates/dat/src/executor.rs#L552).

Note: despite older wording, "executor" here is not where push/PR/comment happen. Those are in `flow.rs` (`publish`, `pr_draft`, `pr_ready`) and `review.rs` (`post_review`) calling `git.rs` / `vcs.rs` directly; the module doc says so at [:4](../../crates/dat/src/executor.rs#L4).

### crates/dat/src/gates.rs

Runs repos.yaml commands. Plain repos run each command in a throwaway container on the agents network behind the proxy; `stack:` repos delegate to `stack::exec` ([03-stacks-and-boxes.md](03-stacks-and-boxes.md)). `setup_host` runs on the host.

- `REGISTRIES` (npm, yarn, packagist always allowed) [crates/dat/src/gates.rs:10](../../crates/dat/src/gates.rs#L10); `OUTPUT_TAIL = 6000` bytes [:11](../../crates/dat/src/gates.rs#L11), `tail` [:14](../../crates/dat/src/gates.rs#L14).
- `GateResult { name, ok, output }` [:21](../../crates/dat/src/gates.rs#L21); `report` (for `dat stack gate`) [:29](../../crates/dat/src/gates.rs#L29).
- `run_cmd`: `docker run --rm --init`, `--read-only`, tmpfs `/tmp` 2g, `--cap-drop ALL`, `no-new-privileges`, 4g memory, 2 CPUs, per-gate proxy key, worktree at `/work`, `CI=true` [:38](../../crates/dat/src/gates.rs#L38).
- `marker(wt)` = `<wt>.setup-done` [:70](../../crates/dat/src/gates.rs#L70); `deps_stamp` hashes manifests and lockfiles at top level and one dir down [:76](../../crates/dat/src/gates.rs#L76).
- `run_host`: `sh -c` in the worktree, provider token as `GITHUB_TOKEN`/`GITLAB_TOKEN`, git hooks and fsmonitor off, 900 s timeout [:102](../../crates/dat/src/gates.rs#L102).
- `setup` [:130](../../crates/dat/src/gates.rs#L130), `tests` [:152](../../crates/dat/src/gates.rs#L152), `green` (lint, typecheck, test, build; stop at first failure) [:163](../../crates/dat/src/gates.rs#L163).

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
- `create_pr` [:94](../../crates/dat/src/vcs.rs#L94), `update_pr` [:138](../../crates/dat/src/vcs.rs#L138), `pr_state` [:160](../../crates/dat/src/vcs.rs#L160), `pr_comments` [:176](../../crates/dat/src/vcs.rs#L176), `ci` (local is always `Success`) [:207](../../crates/dat/src/vcs.rs#L207), `ci_log` (tail via `gates::tail`) [:222](../../crates/dat/src/vcs.rs#L222).
- Review track: `me` [:246](../../crates/dat/src/vcs.rs#L246), `review_requests` [:258](../../crates/dat/src/vcs.rs#L258), `pr_info` [:289](../../crates/dat/src/vcs.rs#L289), `post_comment` [:301](../../crates/dat/src/vcs.rs#L301), `set_review` [:324](../../crates/dat/src/vcs.rs#L324).
- `PrInfo` [:349](../../crates/dat/src/vcs.rs#L349), `bkt` [:404](../../crates/dat/src/vcs.rs#L404), `job_id` [:422](../../crates/dat/src/vcs.rs#L422), `local_page` (HTML review page for sandbox PRs) [:431](../../crates/dat/src/vcs.rs#L431), `aggregate` (Bitbucket statuses) [:464](../../crates/dat/src/vcs.rs#L464).

### crates/dat/src/hosted_vcs.rs

GitHub and GitLab REST implementation behind `Vcs::Hosted`.

- `Hosted::new`: token from `config::provider_token` (Settings secret, else gh/glab login); API URL must be HTTPS with no credentials, query or fragment; 45 s timeout; redirects off [crates/dat/src/hosted_vcs.rs:33](../../crates/dat/src/hosted_vcs.rs#L33).
- `request_url` never logs provider bodies [:94](../../crates/dat/src/hosted_vcs.rs#L94); `pages` (100 per page, at most 1000 pages) [:138](../../crates/dat/src/hosted_vcs.rs#L138).
- `create_pr` (GitLab draft via `Draft: ` title prefix) [:168](../../crates/dat/src/hosted_vcs.rs#L168), `update_pr` (GitHub draft flip via GraphQL) [:208](../../crates/dat/src/hosted_vcs.rs#L208), `review_requests` [:266](../../crates/dat/src/hosted_vcs.rs#L266), `pr_comments` [:288](../../crates/dat/src/hosted_vcs.rs#L288), `post_comment` [:313](../../crates/dat/src/hosted_vcs.rs#L313), `set_review` (GitLab request_changes = unapprove + note) [:364](../../crates/dat/src/hosted_vcs.rs#L364), `ci` (commit status + check runs) [:404](../../crates/dat/src/hosted_vcs.rs#L404), `ci_log` (follows GitHub's signed redirect without the token) [:453](../../crates/dat/src/hosted_vcs.rs#L453).
- `ci_status` (fails closed on `failed|failure|error|canceled`) [:517](../../crates/dat/src/hosted_vcs.rs#L517), `info` (maps to `OPEN|MERGED|DECLINED`) [:537](../../crates/dat/src/hosted_vcs.rs#L537).

### crates/dat/src/git.rs

Host git on run worktrees and source checkouts. Every call is hardened and, for dat worktrees, pinned to a recorded git dir so an agent rewriting `.git` cannot redirect host git.

- `git_cmd` [crates/dat/src/git.rs:14](../../crates/dat/src/git.rs#L14), `pinned_git_dir` [:31](../../crates/dat/src/git.rs#L31), `trusted_git_dir` (migration checks for pre-pin worktrees) [:47](../../crates/dat/src/git.rs#L47), `check_run_worktree` (key `chat` reserved) [:19](../../crates/dat/src/git.rs#L19).
- `fetch_all` (at most every 600 s per git dir, 120 s timeout) [:122](../../crates/dat/src/git.rs#L122).
- Worktree lifecycle: `prepare` [:139](../../crates/dat/src/git.rs#L139), `restart` [:189](../../crates/dat/src/git.rs#L189), `remove_worktree` [:407](../../crates/dat/src/git.rs#L407), `checkout_pr` (fetches into `refs/dat/<key>/head|base`) [:333](../../crates/dat/src/git.rs#L333).
- Checkpoints: `head` [:204](../../crates/dat/src/git.rs#L204), `commit_all` (`add -A`, hooks off) [:210](../../crates/dat/src/git.rs#L210), `reset_to` (`reset --hard` + `clean -qfd`) [:281](../../crates/dat/src/git.rs#L281), `squash` (`reset --soft` + one commit) [:304](../../crates/dat/src/git.rs#L304), `rebase` (aborts and returns conflicting paths) [:314](../../crates/dat/src/git.rs#L314).
- Read-only paths: `snapshot_tree` [:221](../../crates/dat/src/git.rs#L221), `put_back` (returns a count, never names) [:242](../../crates/dat/src/git.rs#L242).
- Diffs always `--no-ext-diff --no-textconv`: `diff` [:289](../../crates/dat/src/git.rs#L289), `diff_refs` [:299](../../crates/dat/src/git.rs#L299), `changed_files` [:371](../../crates/dat/src/git.rs#L371).
- Publish: `push` (`--force-with-lease`, `branch:remote`) [:326](../../crates/dat/src/git.rs#L326), `push_ref` [:493](../../crates/dat/src/git.rs#L493), `update_ref` [:467](../../crates/dat/src/git.rs#L467), `fresh_start` [:486](../../crates/dat/src/git.rs#L486).
- Validation: `valid_sha` [:435](../../crates/dat/src/git.rs#L435), `check_branch` [:441](../../crates/dat/src/git.rs#L441), `refname_ok` [:455](../../crates/dat/src/git.rs#L455), `branch_tips` [:508](../../crates/dat/src/git.rs#L508).

### crates/core/src/git.rs

Shared low-level git command builders.

- `pin_path` = `<wt>.gitdir` [crates/core/src/git.rs:11](../../crates/core/src/git.rs#L11), `read_pin` [:18](../../crates/core/src/git.rs#L18).
- `set_worker_mode` / `worker_mode` [:32](../../crates/core/src/git.rs#L32).
- `hardened`: `core.fsmonitor=false`, `core.hooksPath=/dev/null`; in worker mode also no system/global config or attributes file [:42](../../crates/core/src/git.rs#L42).
- `cmd_in` (sets `GIT_DIR`/`GIT_WORK_TREE`) [:54](../../crates/core/src/git.rs#L54), `pinned_cmd` [:64](../../crates/core/src/git.rs#L64).

### crates/core/src/model.rs

- `IssueState` (21 variants) [crates/core/src/model.rs:8](../../crates/core/src/model.rs#L8); `Event` [:35](../../crates/core/src/model.rs#L35).

### crates/core/src/quota.rs

Estimates quota percentage points each job used.

- `Sample`, `JobSpan` [crates/core/src/quota.rs:10](../../crates/core/src/quota.rs#L10), [:20](../../crates/core/src/quota.rs#L20).
- `per_job`: for each pair of consecutive readings of one credential, the rise is split among that credential's jobs overlapping the interval, weighted by cost times overlap fraction; a rise with no job is not allocated [:28](../../crates/core/src/quota.rs#L28).
- `load` (reads `quota_samples` and `job_finished` events) [:67](../../crates/core/src/quota.rs#L67); `rise` (a newer reset time means a new window counted from 0) [:92](../../crates/core/src/quota.rs#L92).

### crates/dat/src/redact.rs

Collects secret values from mounted `files:` and replaces them with `[redacted]`. Used by `stack.rs` (`scrub`, box start errors) and `boxshell` (streamed output, events); see [03-stacks-and-boxes.md](03-stacks-and-boxes.md).

- `secrets` (JSON strings at any depth, `KEY=VALUE` / `key: value` lines incl. multi-line quoted values; also `\/`-escaped forms; longest first; unreadable file is an error) [crates/dat/src/redact.rs:14](../../crates/dat/src/redact.rs#L14).
- `keep` (at least 8 chars; 2+ character classes or 12+ chars; not numeric, boolean, path-like, localhost or 127.*) [:102](../../crates/dat/src/redact.rs#L102).
- `redact` [:116](../../crates/dat/src/redact.rs#L116), `redact_json` (keys too) [:121](../../crates/dat/src/redact.rs#L121), `LineRedactor` (`push`, `flush`, `finish`) [:133](../../crates/dat/src/redact.rs#L133).

### crates/dat/src/app_packages.rs

- `AppPackage { Coding, Reviews, Chat }`, `defaults()` = all three [crates/dat/src/app_packages.rs:6](../../crates/dat/src/app_packages.rs#L6).
- `features` (`tickets` always true) [:20](../../crates/dat/src/app_packages.rs#L20). Read via `Profile::features` ([crates/dat/src/profile.rs:829](../../crates/dat/src/profile.rs#L829)). Gates: serve's tracker connect and recovery, `poll` vs `poll_reviews`, `step` skipping runs of a disabled feature ([flow.rs:844](../../crates/dat/src/flow.rs#L844)), and `dat start|review` refusing.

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
  J -- yes --> K["poll and poll_reviews, next in 300 s"]
  J -- no --> L
  K --> L{"now >= next_reap?"}
  L -- yes --> M["spawn reap_boxes, every 60 s"]
  L -- no --> N
  M --> N["mcp_recheck every 60 s"]
  N --> O["for each key with state != DONE"]
  O --> P{"insert into active?"}
  P -- "already there" --> O
  P -- new --> Q["tokio::spawn step_cancellable then remove from active"]
  Q --> O
  O --> R["sleep 5 s"] --> I
```

`App::serve` is at [flow.rs:2075](../../crates/dat/src/flow.rs#L2075). The settings revision hashes the profile, repos, agents, credentials and `.env` files ([settings.rs:892](../../crates/dat/src/settings.rs#L892)); a change returns from `serve` once no step is active, and `main.rs` rebuilds the `App` ([main.rs:520](../../crates/dat/src/main.rs#L520)). Runs are visited in `created_at` order ([flow.rs:2118](../../crates/dat/src/flow.rs#L2118)).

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
  A->>A: settle or reuse remote op if any
  A->>A: mcp_prepare
  loop up to creds plus 3 attempts
    A->>E: head of worktree as checkpoint
    A->>P: select credential with running counts
    P-->>A: credential or None
    A->>D: job_started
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

Concurrency has three limits: `App.sem` (`--max-jobs`, default 3) for this machine's jobs ([flow.rs:520](../../crates/dat/src/flow.rs#L520)), per-credential `max_concurrent` via `App.running` ([flow.rs:591-599](../../crates/dat/src/flow.rs#L591)), and a worker's own `jobs:`. A step holds no permit while waiting for gates; the permit is taken only for the job call. Output `status: blocked` fails the step ([flow.rs:693](../../crates/dat/src/flow.rs#L693)). A finished job without structured output gets one tool-less `finalize` call (Read only, 2 turns) fed its final report ([flow.rs:706](../../crates/dat/src/flow.rs#L706)); running out of turns commits a wip and returns `OutOfTurns` ([flow.rs:718](../../crates/dat/src/flow.rs#L718)).

### Step, cancellation and outcome mapping

```mermaid
flowchart TD
  A["step_cancellable"] --> B{"stop_requests row appears? polled every 250 ms"}
  B -- yes --> C["drop step future, close open job_started, save DONE, ack op"]
  B -- "step finishes" --> D["step"]
  D --> E{"feature enabled for this track?"}
  E -- no --> Z["no-op"]
  E -- yes --> F["take_reviews from app, issue track only"]
  F --> G{"request_changes in LOCAL_REVIEW, CI_WAIT, UAT, PR_READY, PR_MONITOR, ESCALATED?"}
  G -- yes --> H["save PLANNING"]
  G -- no --> I["handle state"]
  I --> J{"result"}
  J -- "Ok next" --> K["save next, prev = old state if changed"]
  J -- NoQuota --> L["save WAITING_QUOTA"]
  J -- "other error" --> M["inbox escalation, save ESCALATED"]
```

`step_cancellable` [flow.rs:801](../../crates/dat/src/flow.rs#L801), `step` [flow.rs:841](../../crates/dat/src/flow.rs#L841). An app review with `approve` in `LOCAL_REVIEW` moves straight to `PR_DRAFT` ([flow.rs:867-876](../../crates/dat/src/flow.rs#L867)). For a non-`team` package a change request resets `planning_rounds` to 0; for `team` it decrements by one ([flow.rs:878](../../crates/dat/src/flow.rs#L878)).

### Ticket state machine

Drawn from `handle` ([flow.rs:913-938](../../crates/dat/src/flow.rs#L913)) and the functions it calls. Every non-waiting state can also go to `ESCALATED` (any error) and `WAITING_QUOTA` (`NoQuota`), and any state goes to `DONE` on stop.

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
  CI_WAIT --> CI_WAIT: pending or not yet due
  CI_WAIT --> UAT: success or no CI after 30 min
  CI_WAIT --> PLANNING: CI failed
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

Not drawn to keep it readable: `ESCALATED` with `retry` and `WAITING_QUOTA` with quota available both return to `prev_state` ([flow.rs:1045](../../crates/dat/src/flow.rs#L1045), [flow.rs:928-931](../../crates/dat/src/flow.rs#L928)). `VERIFY` is handled (`before_pr`) but no code transitions into it. `UAT` passes straight to `PR_READY` ([flow.rs:925](../../crates/dat/src/flow.rs#L925)). A tracker update with a new content hash moves `NEEDS_INFO` back to `TRIAGE` ([flow.rs:1908](../../crates/dat/src/flow.rs#L1908)).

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
  P1 -- no --> P2["ensure_worktree: prepare, setup gate, baseline tests once"]
  P2 --> P3{"brief exists?"}
  P3 -- no --> P4["scout agent"]
  P3 -- yes --> P5
  P4 --> P5["manager agent with feedback and previous plan"]
  P5 --> P6{"chunks empty?"}
  P6 -- yes --> ESC
  P6 -- no --> P7{"size big, chunks over max_chunks, or label?"}
  P7 -- yes --> PR["inbox plan_review, PLAN_REVIEW"]
  P7 -- no --> CH["CHUNKS"]
```

`triage` [flow.rs:1056](../../crates/dat/src/flow.rs#L1056), `adopt_pr` (only OPEN PRs with a branch) [flow.rs:1095](../../crates/dat/src/flow.rs#L1095), `ensure_worktree` [flow.rs:1137](../../crates/dat/src/flow.rs#L1137), `planning` [flow.rs:1181](../../crates/dat/src/flow.rs#L1181). The branch name is `vcs_defaults.branch` rendered with `issue_key` ([profile.rs:840](../../crates/dat/src/profile.rs#L840)). A re-triage onto another repo drops the untouched worktree ([flow.rs:1066](../../crates/dat/src/flow.rs#L1066)). A failing setup gate fails the step; a failing baseline only sets `baseline_ok = false`.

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

`chunk` stores its position in `Ctx.chunk_step` and saves after each sub-step, so a restart resumes inside the chunk ([flow.rs:1567-1626](../../crates/dat/src/flow.rs#L1567)). `chunk_base` (HEAD at chunk start) is the diff base for reviewers. Red check: a behaviour change must make the suite fail when the baseline was green; a refactor (`chunk.refactor`) must pass ([flow.rs:1589-1590](../../crates/dat/src/flow.rs#L1589)). `implement` lets the implementer return `status: dispute`; `manager_tiebreak` decides and, if the reviewer side wins, `test_author` fixes the test first; two disputes fail the step ([flow.rs:1628](../../crates/dat/src/flow.rs#L1628)). `review_loop` runs up to 3 reviewer rounds; nits go to `findings` as `deferred` and never block; unresolved blocking findings go to `manager_tiebreak` ([flow.rs:1681](../../crates/dat/src/flow.rs#L1681)).

```mermaid
flowchart LR
  G0["green_fix attempt 0..3"] --> G1["run Green gate"]
  G1 --> G2{"all ok?"}
  G2 -- yes --> G3["done"]
  G2 -- no --> G4{"attempt == 3?"}
  G4 -- yes --> G5["error, ESCALATED"]
  G4 -- no --> G6["implementer with gate_failure"] --> G0
```

`green_fix` [flow.rs:1650](../../crates/dat/src/flow.rs#L1650): the initial run plus up to `MAX_GATE_FIXES = 3` fix jobs.

### Self-review (CODE_REVIEW)

```mermaid
flowchart TD
  A["self_review"] --> B{"profile.review.self_review and not a worker run?"}
  B -- no --> Z["before_pr"]
  B -- yes --> C["diff since pushed_sha or base_sha"]
  C --> D{"done or empty diff?"}
  D -- yes --> F
  D -- no --> E1["code_reviewer per lens, skip done ones by job_idx"]
  E1 --> E2["verifier per candidate, dedupe by same_claim, nits capped"]
  E2 --> F["after_self_review"]
  F --> G{"blocking findings and auto_fixes < 1?"}
  G -- yes --> H["feedback, PLANNING"]
  G -- no --> Z
```

[review.rs:232-342](../../crates/dat/src/review.rs#L232). A new HEAD resets the self-review but keeps `auto_fixes`. Kept findings stay in `Ctx.self_review` for the app's Code review tab.

### PR draft, CI and monitor (executor side effects)

```mermaid
sequenceDiagram
  participant F as flow.rs
  participant E as Executor
  participant G as git.rs on this machine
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
  F->>V: ci of head commit
  alt failed
    F->>V: ci_log tail
    F-->>F: PLANNING with log
  end
  F->>V: update_pr not draft
  F->>T: comment once if comment_on_pr, not for CHAT runs
  F->>V: pr_comments marked seen
  F-->>F: inbox pr_ready, PR_MONITOR
  F->>V: pr_state and pr_comments every 600 s
```

`rebase` [flow.rs:1720](../../crates/dat/src/flow.rs#L1720), `pr_draft` [flow.rs:1757](../../crates/dat/src/flow.rs#L1757), `publish` [flow.rs:1536](../../crates/dat/src/flow.rs#L1536), `ci_wait` [flow.rs:1808](../../crates/dat/src/flow.rs#L1808), `pr_ready` [flow.rs:1838](../../crates/dat/src/flow.rs#L1838), `pr_monitor` [flow.rs:1862](../../crates/dat/src/flow.rs#L1862).

Idempotency:
- `pushed_sha` records what the last push put on the branch; later rounds squash only commits after it, so pushed history is kept. A rebase clears it ([flow.rs:1743](../../crates/dat/src/flow.rs#L1743), [flow.rs:1783-1785](../../crates/dat/src/flow.rs#L1783)).
- A known `ctx.pr` is updated, never re-created; a continued PR (`existing_pr`) keeps its description ([flow.rs:1789-1797](../../crates/dat/src/flow.rs#L1789)).
- `pr_commented` stops a retry from posting the tracker comment twice ([flow.rs:1844-1851](../../crates/dat/src/flow.rs#L1844)).
- `pr_seen` holds comment ids already handled; only new non-empty comments re-plan ([flow.rs:1876-1885](../../crates/dat/src/flow.rs#L1876)).
- Push uses `--force-with-lease` ([git.rs:326](../../crates/dat/src/git.rs#L326)). A worker's fetched commit must contain the run's start before it is published ([flow.rs:1552](../../crates/dat/src/flow.rs#L1552)).
- PR is opened as draft only if the repo has UAT and `vcs_defaults.draft_until_uat` ([flow.rs:1788](../../crates/dat/src/flow.rs#L1788)).
- Local VCS: PR files under `data/local/prs/<repo>/`, CI always `Success`.

### Review state machine

Drawn from `handle` ([flow.rs:914](../../crates/dat/src/flow.rs#L914), [:933-937](../../crates/dat/src/flow.rs#L933)) and `review.rs`. Errors go to `ESCALATED`, `NoQuota` to `WAITING_QUOTA`, stop to `DONE` (not drawn).

```mermaid
stateDiagram-v2
  [*] --> DETECTED
  DETECTED --> REVIEW_CONTEXT
  REVIEW_CONTEXT --> DONE: PR not open
  REVIEW_CONTEXT --> REVIEW_LOOP: checked out head and merge base
  REVIEW_LOOP --> REVIEW_LOOP: next round
  REVIEW_LOOP --> MY_REVIEW: stop rule met, inbox pr_review
  REVIEW_LOOP --> DONE: PR closed
  MY_REVIEW --> MY_REVIEW: nothing submitted
  MY_REVIEW --> REVIEW_WATCH: posted or skipped
  MY_REVIEW --> DONE: PR closed
  REVIEW_WATCH --> REVIEW_WATCH: no new head
  REVIEW_WATCH --> REVIEW_CONTEXT: new head, incremental pass
  REVIEW_WATCH --> DONE: PR merged or declined
  ESCALATED --> DONE: PR closed or stop
  WAITING_QUOTA --> DONE: PR closed
  DONE --> [*]
```

`handle` checks `review_closed` first in `REVIEW_LOOP`, `MY_REVIEW`, `WAITING_QUOTA`, `ESCALATED` ([flow.rs:905-907](../../crates/dat/src/flow.rs#L905)). In `ESCALATED` any answer other than `stop` returns to `prev_state` (or `REVIEW_CONTEXT`) ([flow.rs:1048](../../crates/dat/src/flow.rs#L1048)). Incremental passes diff against `since` = last reviewed head when it is an ancestor of the new head ([review.rs:387](../../crates/dat/src/review.rs#L387)).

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

`review_loop_rounds` [review.rs:427](../../crates/dat/src/review.rs#L427), `stop_after` [review.rs:188](../../crates/dat/src/review.rs#L188), `verify_round` [review.rs:566](../../crates/dat/src/review.rs#L566). A candidate is kept when the verifier says `real` and `relevant` and not `duplicate_of`; nits over `max_nits` are rejected with a reason. Only kept non-nit findings count as "new". Every verdict is written to `findings` as `draft` or `rejected`. Changed file order rotates each round. Light packages use `light_review` instead: one `code_reviewer` and/or `codex_reviewer` pass, dedupe, no verifier ([review.rs:500](../../crates/dat/src/review.rs#L500)).

Posting (`post_review`, [review.rs:708](../../crates/dat/src/review.rs#L708)): inline comments only, anchored to new-side diff lines (file-level when the line is not in the diff, skipped when the file is not in the diff); team drafts get `review.comment_prefix`; `approve` / `request_changes` also set the review verdict. `pass_done` closes draft findings and watches every `PR_CHECK_SECS` ([review.rs:743](../../crates/dat/src/review.rs#L743)).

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

`gates::setup` [gates.rs:130](../../crates/dat/src/gates.rs#L130), `green` [gates.rs:163](../../crates/dat/src/gates.rs#L163), `run_cmd` [gates.rs:38](../../crates/dat/src/gates.rs#L38). Output given back to agents is the last 6000 bytes. The marker `<wt>.setup-done` holds the dependency stamp, so setup reruns when an agent edits a manifest. `LocalExecutor::gate` scrubs errors of mounted secret values ([executor.rs:537](../../crates/dat/src/executor.rs#L537)).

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

`select` [pool.rs:21](../../crates/dat/src/pool.rs#L21). Stream signals update state through `apply` ([pool.rs:66](../../crates/dat/src/pool.rs#L66)): a `rate_limit_event` stores both window utilizations and reset times and sets `available`, `saturating` (any window at or over 0.9) or `exhausted` with `until`; an API error classified `Auth` marks `invalid` (never comes back on its own); a `Quota` error without a prior `exhausted` sets `until = now + 5 h`. `WAITING_QUOTA` is re-checked on every tick with `quota_available` (any credential, either kind) and returns to `prev_state` ([flow.rs:928](../../crates/dat/src/flow.rs#L928), [flow.rs:1003](../../crates/dat/src/flow.rs#L1003)). Per-job quota estimates for the app come from `dat_core::quota::per_job`.

### Tracker polling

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

`poll` [flow.rs:1890](../../crates/dat/src/flow.rs#L1890). The hash covers summary, description and my comments only, so others' comments never re-trigger ([tracker.rs:58](../../crates/dat/src/tracker.rs#L58)). A known `DONE` run with a new hash only gets its ctx and hash refreshed; it is not re-enqueued (only `dat start` re-runs a finished key via `enqueue_with_package`). `poll_reviews` enqueues every new non-draft review request when `review.auto` is on ([review.rs:786](../../crates/dat/src/review.rs#L786)).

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

`recover` [flow.rs:1993](../../crates/dat/src/flow.rs#L1993), `reap_boxes` [flow.rs:2027](../../crates/dat/src/flow.rs#L2027), `box_keep` [flow.rs:316](../../crates/dat/src/flow.rs#L316). Worker runs are never reset here; their first step after a restart runs `settle_remote` ([flow.rs:1414](../../crates/dat/src/flow.rs#L1414)), see [04-workers.md](04-workers.md). Workers are asked to reap for 24 h after a run is `DONE`.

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

`secrets` [redact.rs:14](../../crates/dat/src/redact.rs#L14), `LineRedactor` [redact.rs:133](../../crates/dat/src/redact.rs#L133), `stack::scrub` ([stack.rs:833](../../crates/dat/src/stack.rs#L833)). The orchestrator applies it at the executor boundary (`scrubbed`, [executor.rs:339](../../crates/dat/src/executor.rs#L339)) because git and gate errors name files and those errors end up in events (and in worker op results). `put_back` and `snapshot_tree` never quote file names in errors for the same reason.

## Data

SQLite `data/state.db` (schema in [crates/core/src/schema.rs](../../crates/core/src/schema.rs), opened by [db.rs:8](../../crates/dat/src/db.rs#L8); the app reads and writes it through [crates/api/src/db.rs](../../crates/api/src/db.rs)).

| Table | Columns used | Written by | Read by |
|---|---|---|---|
| `issues` | `key`, `repo`, `state`, `prev_state`, `content_hash`, `ctx` (JSON `Ctx`), `created_at`, `updated_at` | `enqueue*`, `App::save`, `save_ctx`, `poll` | serve loop, CLI `status`/`tickets`, app `issues`/`issue_detail` |
| `events` | `seq`, `ts`, `team_id` (run key), `job_id`, `kind`, `json` | `db::event` everywhere (append-only) | app timeline and usage, `models_used`, `quota::load`, orphan and stop closing |
| `inbox` | `id`, `team_id`, `kind`, `title`, `body_json`, `state` (`open`/`answered`/`closed`), `answer_json` | `inbox_add`, `inbox_once`, app `submit_review` | `waiting_for_me`, `my_review`, `take_reviews`, app inbox |
| `findings` | `id`, `team_id`, `repo`, `source_role`, `json`, `verdict_real`, `verdict_relevant`, `verdict_severity`, `status` (`deferred`/`draft`/`rejected`/`closed`) | `defer_nits`, `verify_round`, `light_review`, `pass_done` | app findings view |
| `credentials` | `id`, `state`, `exhausted_until`, `window`, `five_hour`, `seven_day`, `last_used_at`, `*_reset`, `observed_at` | `save_cred_state` | `pool::select`, `dat creds`, app |
| `quota_samples` | `ts`, `credential_id`, `five_hour`, `seven_day`, `*_reset` | `save_cred_state` (one per fresh reading) | `quota::load`, app quota chart |
| `stop_requests` | `key` | `request_stop`, cleared on enqueue | `step_cancellable` |
| `teams`, `jobs`, `seen` | created by the schema | nothing | nothing |

Common event kinds: `detected`, `placed`, `state`, `job_started`, `job_finished`, `job_lost`, `finalize`, `out_of_turns`, `gate`, `gate_started`, `inbox`, `inbox_answered`, `review`, `existing_pr`, `rebased`, `pr`, `ci`, `synced`, `refs_skipped`, `readonly_put_back`, `self_review`, `review_pass`, `review_round`, `review_posted`, `pr_updated`, `issue_updated`, `box_down`, `box_teardown_failed`.

```mermaid
erDiagram
  issues ||--o{ events : "team_id = key"
  issues ||--o{ inbox : "team_id = key"
  issues ||--o{ findings : "team_id = key"
  issues ||--o| stop_requests : "key"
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
```

Inbox rows for MCP servers use `team_id = mcp:<server>` and are not tied to a run.

Files on disk (relative to the bundle root unless noted):

| Path | Purpose | Code |
|---|---|---|
| `data/state.db` | all state above | [main.rs:499](../../crates/dat/src/main.rs#L499) |
| `data/worktrees/<key>` | run worktree (issue track) or detached PR checkout (review track) | [executor.rs:397](../../crates/dat/src/executor.rs#L397), [review.rs:385](../../crates/dat/src/review.rs#L385) |
| `data/worktrees/<key>.gitdir` | git dir pin | [core/git.rs:11](../../crates/core/src/git.rs#L11) |
| `data/worktrees/<key>.setup-done` | dependency stamp of last good setup | [gates.rs:70](../../crates/dat/src/gates.rs#L70) |
| `data/jobs/<job_id>/` | `input.json`, `stream.jsonl` transcript (read by `files_read`) | [flow.rs:555](../../crates/dat/src/flow.rs#L555), [review.rs:483](../../crates/dat/src/review.rs#L483) |
| `data/jobs/<job_id>.box/box.sock`, `data/b/<8>/` | box shell socket dir (0700) | [executor.rs:271](../../crates/dat/src/executor.rs#L271) |
| `data/proxy/allow/<key>` | per-gate egress allowlist | [gates.rs:40](../../crates/dat/src/gates.rs#L40) |
| `data/boxes/<key>/mounted.json` | files a box mounted, for redaction | [stack.rs:845](../../crates/dat/src/stack.rs#L845) |
| `data/local/prs/<repo>/<id>.json`, `.html`, `.comments.yaml`, `.review.jsonl` | local VCS PRs | [vcs.rs:79](../../crates/dat/src/vcs.rs#L79) |
| `<tracker.local_dir>/<KEY>.yaml`, `<KEY>.comments.log` | local tracker | [tracker.rs:120](../../crates/dat/src/tracker.rs#L120) |
| `data/no-tracker` | placeholder tracker when automation is off or Jira fails | [main.rs:532](../../crates/dat/src/main.rs#L532) |
| `data/cache/jira-me` | cached Jira accountId (acli) | [tracker.rs:87](../../crates/dat/src/tracker.rs#L87) |
| source checkout `refs/dat/run/<key>` | worker run commits fetched back | [flow.rs:1559](../../crates/dat/src/flow.rs#L1559) |
| source checkout `refs/dat/<key>/head`, `refs/dat/<key>/base` | review checkout refs | [git.rs:338](../../crates/dat/src/git.rs#L338) |
| profile templates `pr_body.md`, `jira_comment.md` | PR body and tracker comment | [flow.rs:1774](../../crates/dat/src/flow.rs#L1774), [flow.rs:1845](../../crates/dat/src/flow.rs#L1845) |

## Limits and failure modes

| Limit | Value | Where | On hit |
|---|---|---|---|
| Serve tick | 5 s | [flow.rs:2134](../../crates/dat/src/flow.rs#L2134) | |
| Tracker and review poll | 300 s | [flow.rs:25](../../crates/dat/src/flow.rs#L25) | |
| Box reaper, MCP recheck | 60 s | [flow.rs:2086-2116](../../crates/dat/src/flow.rs#L2086) | |
| Concurrent local jobs | `--max-jobs`, default 3 | [main.rs:104](../../crates/dat/src/main.rs#L104) | step waits for a permit |
| Planning rounds | 4 | [flow.rs:24](../../crates/dat/src/flow.rs#L24) | ESCALATED |
| Debate rounds | 2 (3 reviewer passes) | [flow.rs:22](../../crates/dat/src/flow.rs#L22) | manager_tiebreak, or ESCALATED for red tests and disputes |
| Gate fixes | 3 | [flow.rs:23](../../crates/dat/src/flow.rs#L23) | ESCALATED with gate output |
| Self-review auto fix | 1 per run | [review.rs:331](../../crates/dat/src/review.rs#L331) | findings wait for you |
| Review rounds | `min_rounds` 2, `max_rounds` 4 | [profile.rs:187](../../crates/dat/src/profile.rs#L187) | `saturated` flag in summary |
| Kept nits | `max_nits` 2 | [review.rs:606](../../crates/dat/src/review.rs#L606) | rejected "nit over the cap" |
| Transient job retries | 3, sleeping 30/60/90 s | [flow.rs:559](../../crates/dat/src/flow.rs#L559), [:691](../../crates/dat/src/flow.rs#L691) | step error |
| Credential attempts per call | `creds.len() + 3` | [flow.rs:560](../../crates/dat/src/flow.rs#L560) | NoQuota |
| Finalize call | Read only, 2 turns | [flow.rs:479-486](../../crates/dat/src/flow.rs#L479) | |
| Box shell job timeout floor | 2700 s | [flow.rs:1269](../../crates/dat/src/flow.rs#L1269) | |
| CI poll / PR monitor | 60 s / 600 s | [flow.rs:26-29](../../crates/dat/src/flow.rs#L26) | |
| No CI reported | 1800 s | [flow.rs:31](../../crates/dat/src/flow.rs#L31) | continue to UAT |
| Host setup | 900 s | [gates.rs:110](../../crates/dat/src/gates.rs#L110) | gate fails "timed out" |
| Gate container | 4g RAM, 2 CPUs, 2g /tmp | [gates.rs:54-55](../../crates/dat/src/gates.rs#L54) | |
| Gate output to agents | last 6000 bytes | [gates.rs:11](../../crates/dat/src/gates.rs#L11) | |
| Source fetch | every 600 s max, 120 s timeout | [git.rs:122](../../crates/dat/src/git.rs#L122) | stale refs kept |
| Saturation | 0.9 utilization | [pool.rs:8](../../crates/dat/src/pool.rs#L8) | credential skipped until reset |
| Quota error fallback | 5 h | [pool.rs:9](../../crates/dat/src/pool.rs#L9) | |
| Tracker search | 100 issues | [tracker.rs:133](../../crates/dat/src/tracker.rs#L133) | |
| Provider list pages | 100 per page, 1000 pages | [hosted_vcs.rs:140](../../crates/dat/src/hosted_vcs.rs#L140) | error |
| Hosted HTTP timeout | 45 s | [hosted_vcs.rs:67](../../crates/dat/src/hosted_vcs.rs#L67) | step error |
| Review request fan-out | 12 repos at once | [review.rs:812](../../crates/dat/src/review.rs#L812) | |
| Worker run key | 64 chars, `[A-Za-z0-9_-]` | [flow.rs:278](../../crates/dat/src/flow.rs#L278) | refused at start |
| SQLite busy timeout | 5000 ms | [db.rs:13](../../crates/dat/src/db.rs#L13) | |

Escalation paths (all through `step`'s error arm, [flow.rs:890-897](../../crates/dat/src/flow.rs#L890)): agent `status: blocked`, agent failure or timeout, out of turns in the team pipeline, MCP server down or needing login (also a deduplicated `mcp_down`/`mcp_login` inbox item), rebase conflicts, worker refusals (MCP role on a worker, `setup_host` on a worker, bad run key), any VCS/tracker/git error. Answer `retry` (back to `prev_state`), `stop` (`DONE`), or free text (manager feedback, `PLANNING`; or `TRIAGE` when nothing was built yet).

Other failure behaviour:
- Tracker connect failure at serve start pauses the issue track (local placeholder tracker) but reviews still run ([main.rs:533-539](../../crates/dat/src/main.rs#L533)).
- A crash mid-job leaves uncommitted work; `recover` resets local worktrees to HEAD and removes this root's job containers; `close_orphan_jobs` closes their events.
- A stop cancels the step future (and its containers), writes `job_finished` "stopped by user" for open jobs, and saves `DONE` ([flow.rs:801-839](../../crates/dat/src/flow.rs#L801)).
- A failed box teardown is retried with backoff; the event is written only when the error changes ([flow.rs:2046-2050](../../crates/dat/src/flow.rs#L2046)).
- A read-only path that could not be put back at box shell close fails the job and resets the worktree ([executor.rs:326](../../crates/dat/src/executor.rs#L326)).

## Tests

All unit tests are `#[cfg(test)]` modules inside the source files:

| File | Covers |
|---|---|
| `crates/dat/src/flow.rs` (tests from line 2167) | input digest, read-only base and put-back, recover filter, `needs_box`, reaper flag, box shell timeout, worker pinning and `start_on` locking, drained workers, disabled app packages, local review wait, stop cancelling a step, worker op resume/loss/restart, refs sync, publish ancestry check |
| `crates/dat/src/review.rs` | `ticket_key`, diff anchors, transcript coverage, stop rule, ignored files and security hints |
| `crates/dat/src/pool.rs` | selection rules, window helpers, signal application, transient classification |
| `crates/dat/src/db.rs` | `inbox_once` dedupe, orphan job closing |
| `crates/dat/src/executor.rs` | git op serialization, local worktree git, worker mode filter drivers, job spec with shell, socket dir privacy, failed restore resets, scrubbed git errors |
| `crates/dat/src/gates.rs` | report exit code, hardened host setup git, gate start events, setup rerun on manifest change |
| `crates/dat/src/git.rs` | put-back, merge base, diff drivers off, PR checkout, rebase, pin trust and migration, branch name checks, `branch_tips` |
| `crates/dat/src/tracker.rs`, `vcs.rs`, `hosted_vcs.rs`, `redact.rs`, `app_packages.rs` | trigger and hash, ADF, local PRs, CI aggregation, GitHub/GitLab requests against a local HTTP fixture, redaction rules |
| `crates/core/src/quota.rs`, `crates/core/src/git.rs` | quota split, pinned git command |
| `crates/api/src/db.rs` | app-side reads of the same schema |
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
- ARCHITECTURE §3/§3.2 describe UAT (testing URL resolution, readiness probe, UAT findings back to `PLANNING`). In code `UAT` immediately becomes `PR_READY` ([flow.rs:925](../../crates/dat/src/flow.rs#L925)).
- HOW_IT_WORKS says the host "pushes and opens a draft PR". It is a draft only when the repo has UAT and `draft_until_uat` is on; otherwise a normal PR.
- ARCHITECTURE §7: the PR poller "Haiku classifies each comment" and both pollers keep cursors in `seen`. In code every new non-empty PR comment re-plans (`ponytail` note at [flow.rs:1875](../../crates/dat/src/flow.rs#L1875)), comment ids are kept in `Ctx.pr_seen`, and `seen`, `teams` and `jobs` tables are never used. ARCHITECTURE §6's `credentials` columns (`kind`, `label`, `max_concurrent`, `reserve_for_human`) are not in the schema; those come from config.
- ARCHITECTURE §3 "big ticket": "> 3 chunks, touches > 1 repo, changes DB schema / public API". Code checks `plan.size == "big"`, `chunks > plan_review.max_chunks`, or the configured label ([flow.rs:1208](../../crates/dat/src/flow.rs#L1208)).
- `flow.rs` module doc says "Code review, QA, UAT: later phases"; `CODE_REVIEW` (self-review) is implemented.
