# Orchestrator core (`dat serve`)

The `dat` CLI entry point and the long-running `dat serve` loop that moves every run (ticket to PR, or PR review) through its state machine, one step at a time, in Rust code.

## High level

`dat serve` is the only process that does the work. Every 5 seconds it looks at every run in `data/state.db` that is not `DONE` and starts one *step* for each run that is not already stepping. A step loads the run's state and context JSON, does whatever that state needs (call an agent, run gates, push, open a PR, poll CI), and saves the next state. Every 5 minutes it also polls the issue tracker for trigger comments and, if `review.auto` is on, the PR hosts for review requests.

Agents never decide transitions. An agent job returns structured JSON, and code in `flow.rs` / `review.rs` reads it and picks the next state. Loops have hard caps; a cap, an error, or a blocked agent sends the run to `ESCALATED` with an inbox item. Running out of subscription quota sends it to `WAITING_QUOTA`, which resumes on its own.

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
- **Track**: issue track (`Ctx.review` is `None`, `flow.rs`) or review track (`Ctx.review` is set, `review.rs`).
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
  subgraph Flow["flow.rs (App)"]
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
  subgraph Review["review.rs"]
    RevStates["review_context, review_loop_rounds, verify_round, my_review, review_watch"]
    Self["self_review (CODE_REVIEW)"]
    PollRev["poll_reviews / all_requests"]
  end
  HostMod["host.rs (Host, HostChoice, HostWait, upgrade_runs)"]
  Snap["review_snapshot.rs"]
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

- `Cmd` enum: [crates/dat/src/main.rs:53](../../crates/dat/src/main.rs#L53). `Serve { max_jobs = 3, model }` at [:113](../../crates/dat/src/main.rs#L113).
- Root resolution: `--root`/`DAT_ROOT`, installed root, cwd if it has `profiles/default/profile.yaml`, else an ancestor of the binary: [:775-781](../../crates/dat/src/main.rs#L775). Worker-side commands (`worker daemon|rpc|relay|setup-image`) return before this and need no bundle: [:783-874](../../crates/dat/src/main.rs#L783).
- DB opened at `data/state.db`: [:962](../../crates/dat/src/main.rs#L962).
- Serve loop: [:998](../../crates/dat/src/main.rs#L998). One `flow::ServeShared` (cleanup flag and per-key cleanup turns) outlives every `App` the loop rebuilds. Each pass reloads the profile; if `coding` or `reviews` is enabled it requires isolated gateways, loads agents and credentials, and connects the tracker (falls back to `Tracker::Local { dir: data/no-tracker }` and prints "issue track paused" on failure). Closes orphan jobs (`db::close_orphan_jobs`), then `Arc<App>::serve()`.
- Every start takes `--on <local|worker>` (`HostChoice::from_on`; none = `Default`) and goes through `flow::start_run`: `Cmd::Start` [:1162](../../crates/dat/src/main.rs#L1162), `Cmd::StartChat` [:1178](../../crates/dat/src/main.rs#L1178) (reads the conversation from stdin, key `CHAT-<now>`), `Cmd::Review` [:1221](../../crates/dat/src/main.rs#L1221) (`vcs.pr_info` then `review::enqueue_review_with_package`). `placement` prints what `--on` did [:1540](../../crates/dat/src/main.rs#L1540).
- `Cmd::Move` [:1158](../../crates/dat/src/main.rs#L1158): `flow::move_run` (queues a `move_requests` row). `Cmd::Hosts` [:1234](../../crates/dat/src/main.rs#L1234): `flow::hosts_json`, this machine first, then workers, with the default and any `unavailable` reason (`--review` accepted, ignored).
- `Cmd::Stop` [:1154](../../crates/dat/src/main.rs#L1154): `db::request_stop`.
- `Cmd::Answer` [:1357](../../crates/dat/src/main.rs#L1357): marks an open inbox row answered (same effect as the app's `Host::answer`).
- `Cmd::Creds` [:1367](../../crates/dat/src/main.rs#L1367): prints quota per credential; `--refresh` probes each with a tiny call.
- `Cmd::Run` [:1425-1518](../../crates/dat/src/main.rs#L1425): one job outside the state machine, same credential auto-switch (up to `creds.len()` tries, Quota/Auth switches).
- `Cmd::Status` [:1250](../../crates/dat/src/main.rs#L1250), `Tickets` [:1046](../../crates/dat/src/main.rs#L1046), `Ticket` [:1068](../../crates/dat/src/main.rs#L1068), `Inbox` [:1348](../../crates/dat/src/main.rs#L1348). Other commands are covered on other pages.

### crates/dat/src/flow.rs

Multi-repo runs (peers, `RepoState` per writable repo, per-repo chunks, gates and MRs) are described in [08-peer-repos.md](08-peer-repos.md).

The issue-track state machine, the `dat serve` tick loop, job execution with credential selection and checkpoints, worker run settling, startup recovery and box reaping. `App` is shared by `review.rs`.

- Caps: `MAX_DEBATE_ROUNDS = 2`, `MAX_GATE_FIXES = 3`, `MAX_PLANNING_ROUNDS = 4`, `POLL_SECS = 300`, `CI_CHECK_SECS = 60`, `PR_CHECK_SECS = 600`, `NO_CI_AFTER_SECS = 1800`, `CHAT_PREFIX = "CHAT-"`: [crates/dat/src/flow.rs:24-33](../../crates/dat/src/flow.rs#L24).
- Error markers: `NoQuota` [:113](../../crates/dat/src/flow.rs#L113), `McpUnavailable` [:123](../../crates/dat/src/flow.rs#L123), `OutOfTurns` [:133](../../crates/dat/src/flow.rs#L133).
- Host wait: `PROBE_LIMIT = 10 s`, `PROBE_EVERY = 60`, `IMAGES_LIMIT = 15 s` [:35-39](../../crates/dat/src/flow.rs#L35); `worker_free(state)` (states that never contact the worker: waiting, CI/PR states, `MY_REVIEW`, `REVIEW_WATCH`) [:87](../../crates/dat/src/flow.rs#L87); `probe_failed` (a failed probe waits, a `VersionMismatch` escalates) [:100](../../crates/dat/src/flow.rs#L100).
- `Ctx` [:143](../../crates/dat/src/flow.rs#L143) (new: `source`, `host`, `host_choice`, `host_wait`, `worktree_intent`, and `save_events` written by the next `save`), `RemoteOp` (now with `worker`, and `mcp_grant`: the laptop's worker grant id of a live-MCP job, never its key) [:313](../../crates/dat/src/flow.rs#L313), `input_digest` (FNV-1a of input minus `failing`/`gate_failure`) [:336](../../crates/dat/src/flow.rs#L336).
- `App` [:345](../../crates/dat/src/flow.rs#L345): `conn: Mutex<Connection>`, `running` (jobs per credential), `sem` (`--max-jobs`), `active` (keys being stepped), `reaping`, `remotes` (one `RemoteExecutor` per worker), `settled`, `cleaning` and `cleanup_turns` (shared across `App` rebuilds via `ServeShared` [:379](../../crates/dat/src/flow.rs#L379)).
- `RunningCredential` drop guard decrements `running` [:411](../../crates/dat/src/flow.rs#L411).
- `write_tx` (IMMEDIATE transaction) [:435](../../crates/dat/src/flow.rs#L435); `write_state` (state, ctx, one `state` event and stale inbox closing per real transition, plus a review's cleanup row on first `DONE`) [:441](../../crates/dat/src/flow.rs#L441).
- `needs_box(state)`: `Planning | Chunks | CodeReview | Verify` [:477](../../crates/dat/src/flow.rs#L477).
- Enqueue: `enqueue_with_package` [:544](../../crates/dat/src/flow.rs#L544) (new or `DONE` key becomes `DETECTED` with `host::choose`, plus a `placed` event for an explicit host; else error "already with the team"); `start_run` (settings lock, then `start_run_locked` [:598](../../crates/dat/src/flow.rs#L598): checks an explicit worker against a fresh profile, enqueues in one IMMEDIATE transaction, checks the run key) [:589](../../crates/dat/src/flow.rs#L589); `has_work` [:619](../../crates/dat/src/flow.rs#L619); `move_run` (`dat move`) [:628](../../crates/dat/src/flow.rs#L628); `hosts_json` (`dat hosts --json`) [:656](../../crates/dat/src/flow.rs#L656); `check_worker` (unknown is an error, draining is `HostUnavailable`) [:672](../../crates/dat/src/flow.rs#L672); `check_run_key` (`MAX_WORKER_KEY = 64`, `[A-Za-z0-9_-]`) [:688](../../crates/dat/src/flow.rs#L688); `check_remote_repo` (no `setup_host` on workers) [:698](../../crates/dat/src/flow.rs#L698).
- Persistence: `load` [:766](../../crates/dat/src/flow.rs#L766), `save` (one `write_tx`: `write_state` with a review's `cleanup_intent` when it reaches `DONE`, then `ctx.save_events`) [:775](../../crates/dat/src/flow.rs#L775), `cleanup_intent` [:794](../../crates/dat/src/flow.rs#L794), `save_ctx` [:951](../../crates/dat/src/flow.rs#L951), `inbox_add` (ids get a `-N` suffix on a same-second clash) [:958](../../crates/dat/src/flow.rs#L958), `inbox_answer` [:973](../../crates/dat/src/flow.rs#L973), `models_used` [:986](../../crates/dat/src/flow.rs#L986), `quota_used` [:1005](../../crates/dat/src/flow.rs#L1005).
- Cleanup: `finish_cleanups` (cancel and ack the op on its worker, `forget` the checkout on its host, `drop_review_refs`, delete the row; failures back off 1, 2, 4 … 30 min) [:841](../../crates/dat/src/flow.rs#L841), `cleanup_turn` (one per key) [:918](../../crates/dat/src/flow.rs#L918), `run_cleanups` (every 60 s from `serve`, 60 s per row) [:928](../../crates/dat/src/flow.rs#L928).
- Jobs: `agent` [:1045](../../crates/dat/src/flow.rs#L1045), `agent_job` [:1051](../../crates/dat/src/flow.rs#L1051) (refuses a writable role on a review; on a worker checks `images_ready` before the op is recorded; an unplaced run's op is saved under the settings lock), `mcp_prepare` (`mcp::prepare` on `App.gateway`, plus the `mcp_down`/`mcp_login` Inbox items) [:1378](../../crates/dat/src/flow.rs#L1378); a worker job gets `mcp::worker_grant`, a local one `grant_for` [:1228](../../crates/dat/src/flow.rs#L1228); `job_images` adds `dat/mcp` for a role with live calls [:2608](../../crates/dat/src/flow.rs#L2608), `mcp_recheck` [:1392](../../crates/dat/src/flow.rs#L1392).
- Step machinery: `take_reviews` (issue track: closes as taken) [:1418](../../crates/dat/src/flow.rs#L1418), `pending_reviews` (review track: left open) [:1431](../../crates/dat/src/flow.rs#L1431), `finish_review` (closes one submission with the state it leads to, one transaction) [:1445](../../crates/dat/src/flow.rs#L1445), `step_cancellable` [:1462](../../crates/dat/src/flow.rs#L1462), `step` (runs `apply_move` first; host-wait errors go to `WAITING_HOST`) [:1547](../../crates/dat/src/flow.rs#L1547), `handle` (`waiting_host`, then `resolve_host` and `check_host`, then the state dispatch `match`) [:1638](../../crates/dat/src/flow.rs#L1638), `is_light` [:1689](../../crates/dat/src/flow.rs#L1689).
- Host: `start_default_run` (poller starts) [:2484](../../crates/dat/src/flow.rs#L2484), `run_host` [:2493](../../crates/dat/src/flow.rs#L2493), `resolve_host` [:2504](../../crates/dat/src/flow.rs#L2504), `check_loaded_worker` (the worker as settings have it now equals the loaded one, else wait for the reload) [:2538](../../crates/dat/src/flow.rs#L2538), `check_host` [:2553](../../crates/dat/src/flow.rs#L2553), `host_ready` [:2563](../../crates/dat/src/flow.rs#L2563), `images_ready` [:2597](../../crates/dat/src/flow.rs#L2597), `waiting_host` [:2619](../../crates/dat/src/flow.rs#L2619), `switch_repo` (a `Default` run without work is un-placed when triage changes its repo) [:2672](../../crates/dat/src/flow.rs#L2672), `apply_move` [:2685](../../crates/dat/src/flow.rs#L2685), `refuse_move` [:2759](../../crates/dat/src/flow.rs#L2759), `check_move` [:2774](../../crates/dat/src/flow.rs#L2774).
- Issue states: `light_work` [:1694](../../crates/dat/src/flow.rs#L1694), `before_pr` [:1742](../../crates/dat/src/flow.rs#L1742), `quota_available` [:1752](../../crates/dat/src/flow.rs#L1752), `waiting_for_me` [:1760](../../crates/dat/src/flow.rs#L1760), `triage` [:2094](../../crates/dat/src/flow.rs#L2094), `adopt_pr` [:2140](../../crates/dat/src/flow.rs#L2140), `untouched` [:2173](../../crates/dat/src/flow.rs#L2173), `ensure_worktree` [:2183](../../crates/dat/src/flow.rs#L2183), `planning` [:2256](../../crates/dat/src/flow.rs#L2256), `chunks` [:2363](../../crates/dat/src/flow.rs#L2363), `chunk` [:3384](../../crates/dat/src/flow.rs#L3384), `implement` [:3453](../../crates/dat/src/flow.rs#L3453), `green_fix` [:3480](../../crates/dat/src/flow.rs#L3480), `defer_nits` [:3505](../../crates/dat/src/flow.rs#L3505), `review_loop` [:3520](../../crates/dat/src/flow.rs#L3520), `rebase` [:3599](../../crates/dat/src/flow.rs#L3599), `pr_draft` [:3663](../../crates/dat/src/flow.rs#L3663), `ci_wait` [:3849](../../crates/dat/src/flow.rs#L3849), `pr_ready` [:4064](../../crates/dat/src/flow.rs#L4064), `pr_monitor` [:4093](../../crates/dat/src/flow.rs#L4093).
- Executor glue: `executor` (picks by `run_host`) [:2793](../../crates/dat/src/flow.rs#L2793), `remote` [:2804](../../crates/dat/src/flow.rs#L2804), `box_shell` (raises job timeout to at least 2700 s when a shell is granted) [:2821](../../crates/dat/src/flow.rs#L2821), `gate_spec` [:2863](../../crates/dat/src/flow.rs#L2863), `run_gate` [:2897](../../crates/dat/src/flow.rs#L2897), `readonly_base` [:2951](../../crates/dat/src/flow.rs#L2951), `put_back_readonly` [:2970](../../crates/dat/src/flow.rs#L2970), `sweep_box` [:3001](../../crates/dat/src/flow.rs#L3001), `checkpoint` [:3194](../../crates/dat/src/flow.rs#L3194), `publish` [:3324](../../crates/dat/src/flow.rs#L3324).
- Worker settling: `forget_op` [:3011](../../crates/dat/src/flow.rs#L3011), `discard_work` [:3024](../../crates/dat/src/flow.rs#L3024), `settle_op` [:3037](../../crates/dat/src/flow.rs#L3037), `settle_remote` [:3151](../../crates/dat/src/flow.rs#L3151), `fetch_back` [:3203](../../crates/dat/src/flow.rs#L3203), `start_point` [:3233](../../crates/dat/src/flow.rs#L3233), `sync_refs` [:3283](../../crates/dat/src/flow.rs#L3283), `prepare_review_checkout` (detached checkout at the pinned head, `worktree_intent` around it) [:3083](../../crates/dat/src/flow.rs#L3083), `drop_stale_op` [:3125](../../crates/dat/src/flow.rs#L3125), `op_executor` (the op's recorded worker, else the run's executor) [:3115](../../crates/dat/src/flow.rs#L3115); `settle_op` calls `mcp_restore` before `resume_job` [:3044](../../crates/dat/src/flow.rs#L3044). Details in [04-workers.md](04-workers.md).
- Loop and housekeeping: `poll` [:4168](../../crates/dat/src/flow.rs#L4168), `sweep_surviving_boxes` [:4207](../../crates/dat/src/flow.rs#L4207), `thaw_stranded_boxes` [:4243](../../crates/dat/src/flow.rs#L4243), `stop_crashed_shells` [:4254](../../crates/dat/src/flow.rs#L4254), `recover` [:4278](../../crates/dat/src/flow.rs#L4278), `reap_boxes` [:4312](../../crates/dat/src/flow.rs#L4312), `serve` [:4360](../../crates/dat/src/flow.rs#L4360), `box_keep` (`REAP_ASK_SECS = 86400`) [:721-743](../../crates/dat/src/flow.rs#L721), `jobs_to_recover` [:4649](../../crates/dat/src/flow.rs#L4649).

Invariants:
- HEAD of a run's worktree is always the last finished job's commit; uncommitted work belongs to a job that did not finish and is discarded on recovery.
- `planning_rounds` is incremented and saved before the lead/manager call, so restarts cannot reset the cap ([:1700](../../crates/dat/src/flow.rs#L1700), [:2259](../../crates/dat/src/flow.rs#L2259)). An answer to an `ESCALATED` run (a direction, `retry`, `peers:`) buys another bounded attempt: a light package's lead gets a fresh budget (`planning_rounds = 0`), the team gets one more replan (`min(planning_rounds, MAX) - 1`, so a run escalated by the cap, which holds MAX + 1, may plan once more) ([:1767-1774](../../crates/dat/src/flow.rs#L1767)).
- For worker runs at most one op per run is live; the op is saved in ctx before the job starts and forgotten (then acked) only after its `job_finished` is written.
- `Ctx.worker` is written only by `host::set_host`/`unset_host`. A host is never saved without its `placed` event (one transaction).
- Lock order is always the settings lock, then `App::db`; worker placement and op recording for an unplaced run happen under the settings lock, so `dat worker rm` / a root change cannot race them.

### crates/dat/src/review.rs

Review track for someone else's PR, plus the team's own pre-PR self-review (`CODE_REVIEW`). Also review-request polling. Both run on any host: a review pass is pinned on this machine, checked out detached on the run's machine, and its diffs are read here (`review_snapshot.rs`).

- Lenses: `LENSES` (`correctness`, `blast_radius`, `ticket_fit`, `simplicity`) [crates/dat/src/review.rs:19](../../crates/dat/src/review.rs#L19); `SECURITY` lens added when `security_relevant(diff)` [:32](../../crates/dat/src/review.rs#L32), [:186](../../crates/dat/src/review.rs#L186).
- `Review` (stored in `Ctx.review`; new: `verdict_set`, `carried`, `gen`, `pending`) [:37](../../crates/dat/src/review.rs#L37); `Pass` (one pass's pinned `head`, `merge_base`, `since`, `gen`) [:78](../../crates/dat/src/review.rs#L78); `SelfReview` (in `Ctx.self_review`) [:266](../../crates/dat/src/review.rs#L266).
- `review_key` = `<repo>-pr<id>` [:86](../../crates/dat/src/review.rs#L86); `enqueue_review_with_package` (takes a `HostChoice`; starts `gen` at `db::last_review_gen`) [:95](../../crates/dat/src/review.rs#L95).
- Pure helpers: `ticket_key` [:132](../../crates/dat/src/review.rs#L132), `ignored` (lockfiles, `.min.`, `.map`, `.snap`, `dist/`) [:155](../../crates/dat/src/review.rs#L155), `new_side_lines` [:166](../../crates/dat/src/review.rs#L166), `files_read` (Read tool calls in a transcript) [:202](../../crates/dat/src/review.rs#L202), `stop_after` [:218](../../crates/dat/src/review.rs#L218), `same_claim` [:229](../../crates/dat/src/review.rs#L229).
- States: `self_review` (reads head, diff and changed files through the run's executor, so worker runs are reviewed too) [:281](../../crates/dat/src/review.rs#L281), `after_self_review` [:407](../../crates/dat/src/review.rs#L407), `review_closed` [:445](../../crates/dat/src/review.rs#L445), `snapshot` (this pass's diffs from `Ctx.source`, else an old run's worktree) [:460](../../crates/dat/src/review.rs#L460), `review_context` [:469](../../crates/dat/src/review.rs#L469), `review_loop_rounds` [:570](../../crates/dat/src/review.rs#L570), `light_review` [:641](../../crates/dat/src/review.rs#L641), `verify_round` [:706](../../crates/dat/src/review.rs#L706), `draft_ready` (re-offers `carried` comments) [:781](../../crates/dat/src/review.rs#L781), `my_review` [:830](../../crates/dat/src/review.rs#L830), `submit_drafts` (the card's `post`/`skip` becomes a submission) [:846](../../crates/dat/src/review.rs#L846), `post_reviews` [:873](../../crates/dat/src/review.rs#L873), `post_review` [:901](../../crates/dat/src/review.rs#L901), `refuse_stale` [:946](../../crates/dat/src/review.rs#L946), `pass_done` [:976](../../crates/dat/src/review.rs#L976), `review_watch` [:990](../../crates/dat/src/review.rs#L990).
- Polling: `poll_reviews` (only with `review.auto`; starts through `start_default_run`) [:1019](../../crates/dat/src/review.rs#L1019), `all_requests` (12 concurrent, one `me()` per `vcs:api_url`, drafts dropped) [:1042](../../crates/dat/src/review.rs#L1042), `list_requests` [:1174](../../crates/dat/src/review.rs#L1174).

Invariants: nothing is posted to the VCS until you submit (`my_review` / `review_watch` via `pending_reviews`). A submission stays open until `finish_review` saves its outcome with the next state. A submission is posted only on the head it was made on and only while the PR is still there; otherwise `refuse_stale` posts nothing and keeps my comments as drafts. Comments and the verdict are bound to the reviewed head on GitHub/GitLab. Posted comments are recorded one by one in `Review.posted`, so a resumed post skips them ([:926](../../crates/dat/src/review.rs#L926)); `verdict_set` keeps a retry from setting the verdict twice. A pass never mixes heads: `pending` is saved before anything else and a retry finishes it. Reviewer roles must be read-only. Profile defaults: `min_rounds 2`, `max_rounds 4`, `max_nits 2`, `self_review true`, `auto false` ([crates/dat/src/profile.rs:193](../../crates/dat/src/profile.rs#L193)).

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

### crates/dat/src/executor.rs

The `Executor` trait: every operation on a run's machine (worktree, agent job, gates, git, boxes). `LocalExecutor` is this machine.

- Constants: `DEFAULT_HISTORY_DEPTH = 20`, `REFS_DEPTH = 1`, `MAX_REF_BRANCHES = 1000` [crates/dat/src/executor.rs:24-30](../../crates/dat/src/executor.rs#L24); `MAX_SOCKET_PATH = 107` [:382](../../crates/dat/src/executor.rs#L382).
- Specs: `JobSpec` (serializable; `mcp` skipped so it never leaves this machine, `worker_mcp` carries only key and server names to a worker) [:36](../../crates/dat/src/executor.rs#L36), `GateSpec` [:117](../../crates/dat/src/executor.rs#L117), `ShippedFile` [:147](../../crates/dat/src/executor.rs#L147), `GateKind { Setup, Tests, Green }` [:160](../../crates/dat/src/executor.rs#L160), `GitOp` [:169](../../crates/dat/src/executor.rs#L169), `WorktreeSpec` [:216](../../crates/dat/src/executor.rs#L216), `SyncSpec` [:232](../../crates/dat/src/executor.rs#L232), `FetchSpec` [:257](../../crates/dat/src/executor.rs#L257), `Reaped` [:267](../../crates/dat/src/executor.rs#L267).
- `trait Executor` [:272](../../crates/dat/src/executor.rs#L272) (`mcp_restore` re-registers a worker op's MCP grant before a resume; no-op locally [:296](../../crates/dat/src/executor.rs#L296)); `WorkerMcp { key, servers, endpoint }` [:75](../../crates/dat/src/executor.rs#L75); typed git helpers on `dyn Executor` (`head`, `diff`, `commit_all`, `snapshot_tree`, `put_back`, `reset_to`, `rebase`, `squash`) [:320-360](../../crates/dat/src/executor.rs#L320).
- `box_socket_dir` (0700 dir `data/jobs/<job>.box`, fallback `data/b/<8>`) [:387](../../crates/dat/src/executor.rs#L387), `event_sink` [:405](../../crates/dat/src/executor.rs#L405), `BoxShell` / `close_shell` [:413](../../crates/dat/src/executor.rs#L413), [:444](../../crates/dat/src/executor.rs#L444).
- `scrubbed`: every git and gate error leaves the executor through `stack::scrub` [:551](../../crates/dat/src/executor.rs#L551).
- `LocalExecutor` [:585](../../crates/dat/src/executor.rs#L585): `run_agent` (ensure network, settle worktree, open box shell, `runner::run_with`, close shell) [:659](../../crates/dat/src/executor.rs#L659); `prepare_worktree` at `data/worktrees/<key>` [:753](../../crates/dat/src/executor.rs#L753); `restart` removes the setup marker [:814](../../crates/dat/src/executor.rs#L814); `forget` tears down box and worktree [:824](../../crates/dat/src/executor.rs#L824); `resume_job` always fails locally ("did not survive the restart") [:855](../../crates/dat/src/executor.rs#L855); `gate` [:863](../../crates/dat/src/executor.rs#L863); `git` settles first [:881](../../crates/dat/src/executor.rs#L881).

Note: despite older wording, "executor" here is not where push/PR/comment happen. Those are in `flow.rs` (`publish`, `pr_draft`, `pr_ready`) and `review.rs` (`post_review`) calling `git.rs` / `vcs.rs` directly; the module doc says so at [:4](../../crates/dat/src/executor.rs#L4).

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
- `run_cmd`: `docker run --rm --init`, `--read-only`, tmpfs `/tmp` 2g, `--cap-drop ALL`, `no-new-privileges`, 4g memory, 2 CPUs, per-gate proxy key, worktree at `/work`, `CI=true` [:38](../../crates/dat/src/gates.rs#L38).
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

### crates/dat/src/git.rs

Host git on run worktrees and source checkouts. Every call is hardened and, for dat worktrees, pinned to a recorded git dir so an agent rewriting `.git` cannot redirect host git.

- `git_cmd` [crates/dat/src/git.rs:14](../../crates/dat/src/git.rs#L14), `pinned_git_dir` [:36](../../crates/dat/src/git.rs#L36), `trusted_git_dir` (migration checks for pre-pin worktrees) [:52](../../crates/dat/src/git.rs#L52), `check_run_worktree` (key `chat` reserved) [:20](../../crates/dat/src/git.rs#L20).
- `fetch_all` (at most every 600 s per git dir, 120 s timeout) [:134](../../crates/dat/src/git.rs#L134).
- Worktree lifecycle: `prepare` [:151](../../crates/dat/src/git.rs#L151), `restart` [:201](../../crates/dat/src/git.rs#L201), `remove_worktree` [:604](../../crates/dat/src/git.rs#L604).
- Review pins: `PrPins` [:439](../../crates/dat/src/git.rs#L439), `fetch_pr` (fetches the PR and its destination into the source checkout and pins `refs/dat/<key>/<gen>/head`, `/base`, and `/since` when the last reviewed head is an ancestor) [:448](../../crates/dat/src/git.rs#L448), `prepare_detached` (make or move a detached checkout, never fetches) [:478](../../crates/dat/src/git.rs#L478), `check_review_key` [:526](../../crates/dat/src/git.rs#L526), `drop_review_refs` (generations below `below`, plus pre-generation flat refs) [:534](../../crates/dat/src/git.rs#L534).
- Checkpoints: `head` [:216](../../crates/dat/src/git.rs#L216), `commit_all` (`add -A`, hooks off) [:222](../../crates/dat/src/git.rs#L222), `reset_to` (`reset --hard` + `clean -qfd`) [:343](../../crates/dat/src/git.rs#L343), `squash` (`reset --soft` + one commit) [:373](../../crates/dat/src/git.rs#L373), `rebase` (aborts and returns conflicting paths) [:383](../../crates/dat/src/git.rs#L383).
- Read-only paths: `snapshot_tree` [:268](../../crates/dat/src/git.rs#L268), `put_back` (returns a count, never names) [:298](../../crates/dat/src/git.rs#L298).
- Diffs always `--no-ext-diff --no-textconv`: `diff` [:350](../../crates/dat/src/git.rs#L350), `diff_refs` [:368](../../crates/dat/src/git.rs#L368), `changed_files` [:562](../../crates/dat/src/git.rs#L562), `changed_files_refs` (from any checkout or bare clone) [:567](../../crates/dat/src/git.rs#L567).
- Publish: `push` (`--force-with-lease`, `branch:remote`) [:396](../../crates/dat/src/git.rs#L396), `push_ref` [:739](../../crates/dat/src/git.rs#L739), `update_ref` [:664](../../crates/dat/src/git.rs#L664), `fresh_start` [:704](../../crates/dat/src/git.rs#L704).
- Validation: `valid_sha` [:632](../../crates/dat/src/git.rs#L632), `check_branch` [:638](../../crates/dat/src/git.rs#L638), `refname_ok` [:652](../../crates/dat/src/git.rs#L652), `branch_tips` [:764](../../crates/dat/src/git.rs#L764).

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

Collects secret values from mounted `files:` and replaces them with `[redacted]`. Used by `stack.rs` (`scrub`, box start errors) and `boxshell` (streamed output, events); see [03-stacks-and-boxes.md](03-stacks-and-boxes.md).

- `secrets` (JSON strings at any depth, `KEY=VALUE` / `key: value` lines incl. multi-line quoted values; also `\/`-escaped forms; longest first; unreadable file is an error) [crates/dat/src/redact.rs:14](../../crates/dat/src/redact.rs#L14).
- `keep` (at least 8 chars; 2+ character classes or 12+ chars; not numeric, boolean, path-like, localhost or 127.*) [:102](../../crates/dat/src/redact.rs#L102).
- `redact` [:116](../../crates/dat/src/redact.rs#L116), `redact_json` (keys too) [:121](../../crates/dat/src/redact.rs#L121), `LineRedactor` (`push`, `flush`, `finish`) [:133](../../crates/dat/src/redact.rs#L133).

### crates/dat/src/app_packages.rs

- `AppPackage { Coding, Reviews, Chat }`, `defaults()` = all three [crates/dat/src/app_packages.rs:6](../../crates/dat/src/app_packages.rs#L6).
- `features` (`tickets` always true) [:20](../../crates/dat/src/app_packages.rs#L20). Read via `Profile::features` ([crates/dat/src/profile.rs:1021](../../crates/dat/src/profile.rs#L1021)). Gates: serve's tracker connect and recovery, `poll` vs `poll_reviews`, `step` skipping runs of a disabled feature ([flow.rs:1549](../../crates/dat/src/flow.rs#L1549)), and `dat start|review` refusing.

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
  N --> N2["spawn run_cleanups every 60 s"]
  N2 --> O["for each key with state != DONE"]
  O --> P{"insert into active?"}
  P -- "already there" --> O
  P -- new --> Q["tokio::spawn step_cancellable then remove from active"]
  Q --> O
  O --> R["sleep 5 s"] --> I
```

`App::serve` is at [flow.rs:4360](../../crates/dat/src/flow.rs#L4360). The settings revision hashes the profile, repos, agents, credentials and `.env` files ([settings.rs:1000](../../crates/dat/src/settings.rs#L1000)); a change returns from `serve` once no step is active, and `main.rs` rebuilds the `App` ([main.rs:1020](../../crates/dat/src/main.rs#L1020)), handing it the same `ServeShared` so an old cleanup pass and a new one never overlap. The cleanup pass is spawned at [flow.rs:4399](../../crates/dat/src/flow.rs#L4399). Runs are visited in `created_at` order ([flow.rs:4408](../../crates/dat/src/flow.rs#L4408)).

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

Concurrency has three limits: `App.sem` (`--max-jobs`, default 3) for this machine's jobs ([flow.rs:1115](../../crates/dat/src/flow.rs#L1115)), per-credential `max_concurrent` via `App.running` ([flow.rs:1203-1211](../../crates/dat/src/flow.rs#L1203)), and a worker's own `jobs:`. A step holds no permit while waiting for gates; the permit is taken only for the job call. Output `status: blocked` fails the step ([flow.rs:1339](../../crates/dat/src/flow.rs#L1339)). A finished job without structured output gets one tool-less `finalize` call (Read only, 2 turns) fed its final report ([flow.rs:1352](../../crates/dat/src/flow.rs#L1352)); running out of turns commits a wip and returns `OutOfTurns` ([flow.rs:1368](../../crates/dat/src/flow.rs#L1368)).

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

`step_cancellable` [flow.rs:1462](../../crates/dat/src/flow.rs#L1462), `step` [flow.rs:1547](../../crates/dat/src/flow.rs#L1547). An app review with `approve` in `LOCAL_REVIEW` moves straight to `PR_DRAFT` ([flow.rs:1573-1582](../../crates/dat/src/flow.rs#L1573)). For a non-`team` package a change request resets `planning_rounds` to 0; for `team` it decrements by one ([flow.rs:1585](../../crates/dat/src/flow.rs#L1585)).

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

`start_run` [flow.rs:589](../../crates/dat/src/flow.rs#L589), `enqueue_with_package` [flow.rs:544](../../crates/dat/src/flow.rs#L544), `resolve_host` [flow.rs:2504](../../crates/dat/src/flow.rs#L2504), `check_host` / `host_ready` [flow.rs:2553](../../crates/dat/src/flow.rs#L2553), `images_ready` [flow.rs:2597](../../crates/dat/src/flow.rs#L2597), `Profile::default_host` ([profile.rs:1009](../../crates/dat/src/profile.rs#L1009)). `run_on` is accepted only in `config/local/<profile>/` (profile and repos); the team files refuse it ([profile.rs:957](../../crates/dat/src/profile.rs#L957)). A worker-free state does not fail on a placement error; it is placed (or escalates) when a state needs the worker. Until the repo is known, a `Default` run's jobs (the refiner) use the profile default via `run_host`, and the op records its worker so it is followed there even if the default changes. Triage that changes the repo of a `Default` run with no work un-places it (`switch_repo`).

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

`waiting_host` [flow.rs:2619](../../crates/dat/src/flow.rs#L2619): the inbox card (`host_wait`, after `profile.host_wait` minutes, default 15) shows `can_move` from `has_work`; any answer other than `stop` restarts the wait and probes at once. A `VersionMismatch` from a probe escalates at once. `apply_move` [flow.rs:2685](../../crates/dat/src/flow.rs#L2685) reads a `move_requests` row at the start of every step: refused (`move_refused` event, note) when the run is `DONE`, already there, or `has_work`; otherwise it cancels and acks a left-over op, clears `synced_sha`, sets an explicit host, closes a `host_wait` card, and writes `moved` in one transaction. A worktree (or `worktree_intent`) pins the run to its machine.

### Ticket state machine

Drawn from `handle` ([flow.rs:1638-1663](../../crates/dat/src/flow.rs#L1638)) and the functions it calls. Every non-waiting state can also go to `ESCALATED` (any error), `WAITING_QUOTA` (`NoQuota`) and `WAITING_HOST` (its worker unavailable, see above), and any state goes to `DONE` on stop.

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

Not drawn to keep it readable: `ESCALATED` with `retry` and `WAITING_QUOTA` with quota available both return to `prev_state` ([flow.rs:1810](../../crates/dat/src/flow.rs#L1810), [flow.rs:1675-1678](../../crates/dat/src/flow.rs#L1675)). `VERIFY` is handled (`before_pr`) but no code transitions into it. `UAT` passes straight to `PR_READY` ([flow.rs:1672](../../crates/dat/src/flow.rs#L1672)). A tracker update with a new content hash moves `NEEDS_INFO` back to `TRIAGE` ([flow.rs:4191](../../crates/dat/src/flow.rs#L4191)).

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

`triage` [flow.rs:2094](../../crates/dat/src/flow.rs#L2094), `adopt_pr` (only OPEN PRs with a branch) [flow.rs:2140](../../crates/dat/src/flow.rs#L2140), `ensure_worktree` [flow.rs:2183](../../crates/dat/src/flow.rs#L2183), `planning` [flow.rs:2256](../../crates/dat/src/flow.rs#L2256). The branch name is `vcs_defaults.branch` rendered with `issue_key` ([profile.rs:1032](../../crates/dat/src/profile.rs#L1032)). A re-triage onto another repo drops the untouched worktree ([flow.rs:2105](../../crates/dat/src/flow.rs#L2105)). A failing setup gate fails the step only before the baseline has run (`baseline_ok` unset): then the environment itself is broken and a person must look. Once work has started, a red setup is the run's own doing (a bad manifest), so planning goes on and the gates, which rerun setup, hand it to the agents ([flow.rs:2243](../../crates/dat/src/flow.rs#L2243)). A failing baseline only sets `baseline_ok = false`. A replan does not restart from scratch: `done_chunks` (earlier plans' finished chunks plus the current plan's chunks before `chunk_idx`, [flow.rs:4464](../../crates/dat/src/flow.rs#L4464)) goes to the manager, which plans only the remaining work, and is kept in `Ctx.done_chunks` for the next replan and for `pr_writer` ([flow.rs:2272](../../crates/dat/src/flow.rs#L2272), [flow.rs:2297](../../crates/dat/src/flow.rs#L2297)).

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

`chunk` stores its position in `Ctx.chunk_step` and saves after each sub-step, so a restart resumes inside the chunk ([flow.rs:3392-3451](../../crates/dat/src/flow.rs#L3392)). `chunk_base` (HEAD at chunk start) is the diff base for reviewers. Red check: a behaviour change must make the suite fail when the baseline was green; a refactor (`chunk.refactor`) must pass ([flow.rs:3422-3423](../../crates/dat/src/flow.rs#L3422)). `implement` lets the implementer return `status: dispute`; `manager_tiebreak` decides and, if the reviewer side wins, `test_author` fixes the test first; two disputes fail the step ([flow.rs:3466](../../crates/dat/src/flow.rs#L3466)). `review_loop` runs up to 3 reviewer rounds; nits go to `findings` as `deferred` and never block; unresolved blocking findings go to `manager_tiebreak` ([flow.rs:3531](../../crates/dat/src/flow.rs#L3531)). Findings are routed by `route_findings` ([flow.rs:510](../../crates/dat/src/flow.rs#L510)): those the reviewer marks `fix_by: test_author` (a missing or wrong test, which the implementer can't edit) go to the test author, the rest to the author, both in the rounds and when the tiebreak sides with the reviewer ([flow.rs:3536](../../crates/dat/src/flow.rs#L3536)). After a tiebreak for the reviewer, the reviewer checks the applied instruction once; still blocking escalates ([flow.rs:3557](../../crates/dat/src/flow.rs#L3557)).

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

`green_fix` [flow.rs:3480](../../crates/dat/src/flow.rs#L3480): the initial run plus up to `MAX_GATE_FIXES = 3` fix jobs. A failure in a test file the implementer can't edit (e.g. lint that only shows once the imported code exists) comes back as `status: dispute`; the test author then fixes it in the tests, keeping what they assert ([flow.rs:3495](../../crates/dat/src/flow.rs#L3495)).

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

[review.rs:281-376](../../crates/dat/src/review.rs#L281). Runs on workers too since af3c47e: every read goes through the executor first, so a failed RPC loses no state. A new HEAD resets the self-review but keeps `auto_fixes`. Kept findings stay in `Ctx.self_review` for the app's Code review tab.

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

`rebase` [flow.rs:3634](../../crates/dat/src/flow.rs#L3634), `pr_draft` [flow.rs:3663](../../crates/dat/src/flow.rs#L3663), `publish` [flow.rs:3324](../../crates/dat/src/flow.rs#L3324), `ci_wait` [flow.rs:3904](../../crates/dat/src/flow.rs#L3904), `pr_ready` [flow.rs:4064](../../crates/dat/src/flow.rs#L4064), `pr_monitor` [flow.rs:4093](../../crates/dat/src/flow.rs#L4093).

An unreadable CI log retains its retrieval error in the `ci_failure` card instead of sending
an agent to guess at source changes. DAT polls the published commit every 60 seconds and
automatically continues, closing the card, when CI passes. Paste the failed step's output
to start a repair, `retry` to fetch the status/log again, or `stop` to end the run.
The last attempted commit/execution is persisted as `ctx.ci_fix`, so a restart does not
repeat the same repair. A known failure is never treated as absent CI after the 30-minute grace period.

Idempotency:
- `pushed_sha` records what the last push put on the branch; later rounds squash only commits after it, so pushed history is kept. A rebase clears it ([flow.rs:4438](../../crates/dat/src/flow.rs#L4438), [flow.rs:3693-3695](../../crates/dat/src/flow.rs#L3693)).
- A known `ctx.pr` is updated, never re-created; a continued PR (`existing_pr`) keeps its description ([flow.rs:3702-3710](../../crates/dat/src/flow.rs#L3702)).
- `pr_commented` stops a retry from posting the tracker comment twice ([flow.rs:4080-4087](../../crates/dat/src/flow.rs#L4080)).
- `pr_seen` holds comment ids already handled; only new non-empty comments re-plan ([flow.rs:4115-4124](../../crates/dat/src/flow.rs#L4115)).
- Push uses `--force-with-lease` ([git.rs:406](../../crates/dat/src/git.rs#L406)). A worker's fetched commit must contain the run's start before it is published ([flow.rs:3359](../../crates/dat/src/flow.rs#L3359)).
- PR is opened as draft only if the repo has UAT and `vcs_defaults.draft_until_uat` ([flow.rs:3691](../../crates/dat/src/flow.rs#L3691)).
- Local VCS: PR files under `data/local/prs/<repo>/`, CI always `Success`.

### Review state machine

Drawn from `handle` ([flow.rs:1638](../../crates/dat/src/flow.rs#L1638), [:1681-1685](../../crates/dat/src/flow.rs#L1681)) and `review.rs`. Errors go to `ESCALATED`, `NoQuota` to `WAITING_QUOTA`, an unavailable worker (in `REVIEW_CONTEXT` or `REVIEW_LOOP`) to `WAITING_HOST`, stop to `DONE` (not drawn).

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

`handle` checks `review_closed` first in `REVIEW_LOOP`, `MY_REVIEW`, `WAITING_QUOTA`, `ESCALATED` ([flow.rs:1652-1654](../../crates/dat/src/flow.rs#L1652)). In `ESCALATED` any answer other than `stop` returns to `prev_state` (or `REVIEW_CONTEXT`) ([flow.rs:1812](../../crates/dat/src/flow.rs#L1812)). Incremental passes diff against `since` = last reviewed head when it is an ancestor of the new head, pinned by `fetch_pr` ([git.rs:442](../../crates/dat/src/git.rs#L442)). Reaching `DONE` writes a cleanup row in the same transaction (see Review pass and cleanup).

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

`review_loop_rounds` [review.rs:570](../../crates/dat/src/review.rs#L570), `stop_after` [review.rs:218](../../crates/dat/src/review.rs#L218), `verify_round` [review.rs:706](../../crates/dat/src/review.rs#L706). A candidate is kept when the verifier says `real` and `relevant` and not `duplicate_of`; nits over `max_nits` are rejected with a reason. Only kept non-nit findings count as "new". Every verdict is written to `findings` as `draft` or `rejected`. Changed file order rotates each round. Light packages use `light_review` instead: one `code_reviewer` and/or `codex_reviewer` pass, dedupe, no verifier ([review.rs:641](../../crates/dat/src/review.rs#L641)).

Posting (`post_review`, [review.rs:901](../../crates/dat/src/review.rs#L901)): only when the submission's `head` is the pass's head and the PR has not moved, else `refuse_stale` ([review.rs:946](../../crates/dat/src/review.rs#L946)) posts nothing, carries my comments to the next draft and goes back to `MY_REVIEW` (same head) or `REVIEW_CONTEXT` (PR moved). Inline comments only, anchored to new-side lines of the snapshot's full diff (read on this machine) (file-level when the line is not in the diff, skipped when the file is not in the diff); team drafts get `review.comment_prefix`; `approve` / `request_changes` also set the review verdict. `pass_done` closes draft findings and watches every `PR_CHECK_SECS` ([review.rs:976](../../crates/dat/src/review.rs#L976)).

### Review pass and cleanup

```mermaid
sequenceDiagram
  participant R as review_context
  participant V as Vcs
  participant G as git.rs on this machine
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

`review_context` [review.rs:469](../../crates/dat/src/review.rs#L469), `fetch_pr` [git.rs:448](../../crates/dat/src/git.rs#L448), `prepare_review_checkout` [flow.rs:3083](../../crates/dat/src/flow.rs#L3083), `snapshot` [review.rs:460](../../crates/dat/src/review.rs#L460), `cleanup_intent` [flow.rs:794](../../crates/dat/src/flow.rs#L794), `finish_cleanups` [flow.rs:841](../../crates/dat/src/flow.rs#L841). A retry finishes the same `pending` pass unless the PR head moved past it, then a new generation is pinned. A new run of a reused key first runs the key's pending cleanup on its host (waiting for its turn), so an old forget can never remove the new checkout. Issue runs keep their worktree at `DONE`; only reviews get cleanup rows. `dat worker rm` is refused while cleanup rows wait for that worker (`--drop-cleanup` forgets them, see [04-workers.md](04-workers.md)). The app's Code review pane reads the same pinned diff from `ctx.source` (worker issue runs: the last fetched-back checkpoint), see [06-desktop-app.md](06-desktop-app.md).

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

`gates::setup` [gates.rs:176](../../crates/dat/src/gates.rs#L176), `green` [gates.rs:210](../../crates/dat/src/gates.rs#L210), `run_cmd` [gates.rs:38](../../crates/dat/src/gates.rs#L38). Output given back to agents is the last 6000 bytes. The marker `<wt>.setup-done` holds the dependency stamp, so setup reruns when an agent edits a manifest. `LocalExecutor::gate` scrubs errors of mounted secret values ([executor.rs:863](../../crates/dat/src/executor.rs#L863)).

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

`select` [pool.rs:21](../../crates/dat/src/pool.rs#L21). Stream signals update state through `apply` ([pool.rs:66](../../crates/dat/src/pool.rs#L66)): a `rate_limit_event` stores both window utilizations and reset times and sets `available`, `saturating` (any window at or over 0.9) or `exhausted` with `until`; an API error classified `Auth` marks `invalid` (never comes back on its own); a `Quota` error without a prior `exhausted` sets `until = now + 5 h`. `WAITING_QUOTA` is re-checked on every tick with `quota_available` (any credential, either kind) and returns to `prev_state` ([flow.rs:1675](../../crates/dat/src/flow.rs#L1675), [flow.rs:1677](../../crates/dat/src/flow.rs#L1677)). Per-job quota estimates for the app come from `dat_core::quota::per_job`.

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

`poll` [flow.rs:4168](../../crates/dat/src/flow.rs#L4168). The hash covers summary, description and my comments only, so others' comments never re-trigger ([tracker.rs:58](../../crates/dat/src/tracker.rs#L58)). A known `DONE` run with a new hash only gets its ctx and hash refreshed; it is not re-enqueued (only `dat start` re-runs a finished key via `enqueue_with_package`). `poll_reviews` enqueues every new non-draft review request when `review.auto` is on ([review.rs:1019](../../crates/dat/src/review.rs#L1019)).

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

`recover` [flow.rs:4278](../../crates/dat/src/flow.rs#L4278), `reap_boxes` [flow.rs:4312](../../crates/dat/src/flow.rs#L4312), `box_keep` [flow.rs:721](../../crates/dat/src/flow.rs#L721). Worker runs are never reset here; their first step after a restart runs `settle_remote` ([flow.rs:3151](../../crates/dat/src/flow.rs#L3151)), see [04-workers.md](04-workers.md). Workers are asked to reap for 24 h after a run is `DONE`.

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

`secrets` [redact.rs:14](../../crates/dat/src/redact.rs#L14), `LineRedactor` [redact.rs:133](../../crates/dat/src/redact.rs#L133), `stack::scrub` ([stack.rs:1059](../../crates/dat/src/stack.rs#L1059)). The orchestrator applies it at the executor boundary (`scrubbed`, [executor.rs:551](../../crates/dat/src/executor.rs#L551)) because git and gate errors name files and those errors end up in events (and in worker op results). `put_back` and `snapshot_tree` never quote file names in errors for the same reason.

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
| `data/state.db` | all state above | [main.rs:962](../../crates/dat/src/main.rs#L962) |
| `data/worktrees/<key>` | run worktree (issue track) or detached PR checkout (review track) | [executor.rs:618](../../crates/dat/src/executor.rs#L618), [flow.rs:2183](../../crates/dat/src/flow.rs#L2183) |
| `data/worktrees/<key>.gitdir` | git dir pin | [core/git.rs:11](../../crates/core/src/git.rs#L11) |
| `data/worktrees/<key>.setup-done` | dependency stamp of last good setup | [gates.rs:112](../../crates/dat/src/gates.rs#L112) |
| `data/jobs/<job_id>/` | `input.json`, `stream.jsonl` transcript (read by `files_read`) | [flow.rs:1171](../../crates/dat/src/flow.rs#L1171), [review.rs:624](../../crates/dat/src/review.rs#L624) |
| `data/jobs/<job_id>.box/box.sock`, `data/b/<8>/` | box shell socket dir (0700) | [executor.rs:387](../../crates/dat/src/executor.rs#L387) |
| `data/proxy/allow/<key>` | per-gate egress allowlist | [gates.rs:41](../../crates/dat/src/gates.rs#L41) |
| `data/boxes/<key>/mounted.json` | files a box mounted, for redaction | [stack.rs:1080](../../crates/dat/src/stack.rs#L1080) |
| `data/local/prs/<repo>/<id>.json`, `.html`, `.comments.yaml`, `.review.jsonl` | local VCS PRs | [vcs.rs:84](../../crates/dat/src/vcs.rs#L84) |
| `<tracker.local_dir>/<KEY>.yaml`, `<KEY>.comments.log` | local tracker | [tracker.rs:118](../../crates/dat/src/tracker.rs#L118) |
| `data/no-tracker` | placeholder tracker when automation is off or Jira fails | [main.rs:1011](../../crates/dat/src/main.rs#L1011) |
| `data/cache/jira-me` | cached Jira accountId (acli) | [tracker.rs:87](../../crates/dat/src/tracker.rs#L87) |
| source checkout `refs/dat/run/<key>` | worker run commits fetched back | [flow.rs:3359](../../crates/dat/src/flow.rs#L3359) |
| source checkout `refs/dat/<key>/<gen>/head`, `/base`, `/since` | review pass pins (older generations dropped on activation, all at cleanup) | [git.rs:440](../../crates/dat/src/git.rs#L440) |
| profile templates `pr_body.md`, `jira_comment.md` | PR body and tracker comment | [flow.rs:3716](../../crates/dat/src/flow.rs#L3716), [flow.rs:4075](../../crates/dat/src/flow.rs#L4075) |

## Limits and failure modes

| Limit | Value | Where | On hit |
|---|---|---|---|
| Serve tick | 5 s | [flow.rs:4424](../../crates/dat/src/flow.rs#L4424) | |
| Tracker and review poll | 300 s | [flow.rs:27](../../crates/dat/src/flow.rs#L27) | |
| Box reaper, MCP recheck | 60 s | [flow.rs:4393-4423](../../crates/dat/src/flow.rs#L4393) | |
| Concurrent local jobs | `--max-jobs`, default 3 | [main.rs:114](../../crates/dat/src/main.rs#L114) | step waits for a permit |
| Planning rounds | 4 | [flow.rs:26](../../crates/dat/src/flow.rs#L26) | ESCALATED |
| Debate rounds | 2 (3 reviewer passes) | [flow.rs:24](../../crates/dat/src/flow.rs#L24) | manager_tiebreak, or ESCALATED for red tests and disputes |
| Gate fixes | 3 | [flow.rs:25](../../crates/dat/src/flow.rs#L25) | ESCALATED with gate output |
| Self-review auto fix | 1 per run | [review.rs:412](../../crates/dat/src/review.rs#L412) | findings wait for you |
| Review rounds | `min_rounds` 2, `max_rounds` 4 | [profile.rs:193](../../crates/dat/src/profile.rs#L193) | `saturated` flag in summary |
| Kept nits | `max_nits` 2 | [review.rs:747](../../crates/dat/src/review.rs#L747) | rejected "nit over the cap" |
| Transient job retries | 3, sleeping 30/60/90 s | [flow.rs:1152](../../crates/dat/src/flow.rs#L1152), [:1337](../../crates/dat/src/flow.rs#L1337) | step error |
| Credential attempts per call | `creds.len() + 3` | [flow.rs:1153](../../crates/dat/src/flow.rs#L1153) | NoQuota |
| Finalize call | Read only, 2 turns | [flow.rs:1064-1071](../../crates/dat/src/flow.rs#L1064) | |
| Box shell job timeout floor | 2700 s | [flow.rs:2836](../../crates/dat/src/flow.rs#L2836) | |
| CI poll / PR monitor | 60 s / 600 s | [flow.rs:28-31](../../crates/dat/src/flow.rs#L28) | |
| No CI reported | 1800 s | [flow.rs:33](../../crates/dat/src/flow.rs#L33) | continue to UAT |
| Host setup | 900 s | [gates.rs:154](../../crates/dat/src/gates.rs#L154) | gate fails "timed out" |
| Gate container | 4g RAM, 2 CPUs, 2g /tmp | [gates.rs:56-57](../../crates/dat/src/gates.rs#L56) | |
| Gate output to agents | last 6000 bytes | [gates.rs:11](../../crates/dat/src/gates.rs#L11) | |
| Source fetch | every 600 s max, 120 s timeout | [git.rs:134](../../crates/dat/src/git.rs#L134) | stale refs kept |
| Saturation | 0.9 utilization | [pool.rs:8](../../crates/dat/src/pool.rs#L8) | credential skipped until reset |
| Quota error fallback | 5 h | [pool.rs:9](../../crates/dat/src/pool.rs#L9) | |
| Tracker search | 100 issues | [tracker.rs:133](../../crates/dat/src/tracker.rs#L133) | |
| Provider list pages | 100 per page, 1000 pages | [hosted_vcs.rs:141](../../crates/dat/src/hosted_vcs.rs#L141) | error |
| Hosted HTTP timeout | 45 s | [hosted_vcs.rs:67](../../crates/dat/src/hosted_vcs.rs#L67) | step error |
| Review request fan-out | 12 repos at once | [review.rs:1045](../../crates/dat/src/review.rs#L1045) | |
| Worker run key | 64 chars, `[A-Za-z0-9_-]` | [flow.rs:684](../../crates/dat/src/flow.rs#L684) | refused at start |
| SQLite busy timeout | 5000 ms | [db.rs:13](../../crates/dat/src/db.rs#L13) | |
| Host probe | one handshake within 10 s, at most every 60 s while waiting | [flow.rs:35-36](../../crates/dat/src/flow.rs#L35) | `WAITING_HOST` |
| Worker images check | 15 s | [flow.rs:83](../../crates/dat/src/flow.rs#L83) | `WAITING_HOST` |
| Host wait before inbox | `host_wait` 15 min | [profile.rs:77](../../crates/dat/src/profile.rs#L77) | inbox `host_wait` card, run keeps waiting |
| Cleanup pass | every 60 s, 60 s per row from the loop | [flow.rs:872](../../crates/dat/src/flow.rs#L872) | row backs off |
| Cleanup backoff | 1, 2, 4 … 30 min | [flow.rs:891](../../crates/dat/src/flow.rs#L891) | retried |
| Inbox id clash | 100 suffixes per second | [schema.rs](../../crates/core/src/schema.rs) | `inbox_add` error |

Escalation paths (all through `step`'s error arm, [flow.rs:1620-1633](../../crates/dat/src/flow.rs#L1620)): agent `status: blocked`, agent failure or timeout, out of turns in the team pipeline, MCP server down or needing login (also a deduplicated `mcp_down`/`mcp_login` inbox item), rebase conflicts, worker refusals (`setup_host` on a worker, bad run key, unknown worker, worker protocol mismatch), a writable role on a PR review, any VCS/tracker/git error. Not escalations: an unreachable, draining, changed-in-settings or stale-image worker (and `WorkerLost`) go to `WAITING_HOST`. Answer `retry` (back to `prev_state`), `stop` (`DONE`), or free text (manager feedback, `PLANNING`; or `TRIAGE` when nothing was built yet).

Other failure behaviour:
- Tracker connect failure at serve start pauses the issue track (local placeholder tracker) but reviews still run ([main.rs:1012-1018](../../crates/dat/src/main.rs#L1012)).
- A crash mid-job leaves uncommitted work; `recover` resets local worktrees to HEAD and removes this root's job containers; `close_orphan_jobs` closes their events.
- A stop cancels the step future (and its containers), writes `job_finished` "stopped by user" for open jobs, and saves `DONE` ([flow.rs:1462-1524](../../crates/dat/src/flow.rs#L1462)).
- A failed box teardown is retried with backoff; the event is written only when the error changes ([flow.rs:4331-4335](../../crates/dat/src/flow.rs#L4331)).
- A review submission made on an older head, or while the PR moved, is never posted (`review_stale` event, comments carried). A forge outage while posting keeps the submission open for the retry.
- `prepare_worktree` that never answers leaves `worktree_intent` set: the run counts as having work on that machine (cannot move) until a retry settles it.
- A read-only path that could not be put back at box shell close fails the job and resets the worktree ([executor.rs:444](../../crates/dat/src/executor.rs#L444)).

## Tests

All unit tests are `#[cfg(test)]` modules inside the source files:

| File | Covers |
|---|---|
| `crates/dat/src/flow.rs` (tests from line 2940) | input digest, read-only base and put-back, recover filter, `needs_box`, `worker_free`, reaper flag, box shell timeout, `hosts_json`, `start_run` host choice and settings-lock order, default placement (repo known, repo changed, draining, down, escalates once), `dat move` (applied, refused, concurrent request, from an op's worker, ends a wait), `WAITING_HOST` wait and resume, worker image checks, `worktree_intent` after a lost prepare, review passes (pinned then detached, retry finishes the same pass, moved PR gets a new generation, force push, beyond worker depth, posting and watching without the worker), stale and failed posting keeps my review, cleanup rows and key reuse, self-review on a worker, disabled app packages, local review wait, stop cancelling a step, worker op resume/loss/restart, refs sync, publish ancestry check |
| `crates/dat/src/host.rs` | `set_host` as the only writer of `worker`, `upgrade_runs` once per run, bad ctx never breaks `db::open` and takes no write lock |
| `crates/dat/src/review_snapshot.rs` | snapshot equals a checkout's triple-dot diff (also bare clone and no origin), source before old worktree |
| `crates/dat/src/review.rs` | `ticket_key`, diff anchors, transcript coverage, stop rule, ignored files and security hints |
| `crates/dat/src/pool.rs` | selection rules, window helpers, signal application, transient classification |
| `crates/dat/src/db.rs` | `inbox_once` dedupe and same-second reopen, orphan job closing |
| `crates/dat/src/executor.rs` | git op serialization, local worktree git, worker mode filter drivers, job spec with shell, socket dir privacy, failed restore resets, scrubbed git errors |
| `crates/dat/src/gates.rs` | report exit code, hardened host setup git, gate start events, setup rerun on manifest change |
| `crates/dat/src/git.rs` | put-back, merge base, diff drivers off, `fetch_pr` generations (also without an origin, ref names only), detached prepare, review key and ref dropping, rebase, pin trust and migration, branch name checks, `branch_tips` |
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
- ARCHITECTURE §3/§3.2 describe UAT (testing URL resolution, readiness probe, UAT findings back to `PLANNING`). In code `UAT` immediately becomes `PR_READY` ([flow.rs:1672](../../crates/dat/src/flow.rs#L1672)).
- HOW_IT_WORKS says the host "pushes and opens a draft PR". It is a draft only when the repo has UAT and `draft_until_uat` is on; otherwise a normal PR.
- ARCHITECTURE §7: the PR poller "Haiku classifies each comment" and both pollers keep cursors in `seen`. In code every new non-empty PR comment re-plans (`ponytail` note at [flow.rs:4109](../../crates/dat/src/flow.rs#L4109)), comment ids are kept in `Ctx.pr_seen`, and `seen`, `teams` and `jobs` tables are never used. ARCHITECTURE §6's `credentials` columns (`kind`, `label`, `max_concurrent`, `reserve_for_human`) are not in the schema; those come from config.
- ARCHITECTURE §3 "big ticket": "> 3 chunks, touches > 1 repo, changes DB schema / public API". Code checks `plan.size == "big"`, `chunks > plan_review.max_chunks`, or the configured label ([flow.rs:2335](../../crates/dat/src/flow.rs#L2335)).
- `flow.rs` module doc says "Code review, QA, UAT: later phases"; `CODE_REVIEW` (self-review) is implemented.
- ARCHITECTURE §6 schema (updated by af3c47e) lists `cleanup` but not `move_requests`, labels `cleanup` "(§3.5)" where the design is run host spec §5.6, and its inbox kinds lack `host_wait`, `pr_review` and `review`.
