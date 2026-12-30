# Desktop app (Tauri + React) and the dat-api crate

`dat-app` is a Tauri 2 window plus tray icon over one dat root on this machine. The React UI
calls Rust commands. Those read `data/state.db` directly or run the `dat` CLI. `dat-api` is the
host-side logic it shares with `dat remote serve`.

## High level

The app does no orchestration. `dat serve` ([01-orchestrator.md](01-orchestrator.md)) advances
runs and writes `data/state.db`. The app shows that state, and your decisions (inbox answers,
review verdicts, run starts) go back as small DB writes or `dat <subcommand>` calls. Anything
that needs a credential (tracker, PR host, settings, secrets, chat tokens) goes through the
`dat` CLI, so the app process never holds tokens ([`crates/api/src/lib.rs:54`](../../crates/api/src/lib.rs#L54)).

All host logic is in the `dat-api` crate (`crates/api`, type `Host`). The desktop calls it in
two ways. The 19 commands a phone also gets go through the same dispatch table that
`dat remote serve` uses (`dat_remote::server::dispatch`). The desktop-only commands call `Host`
methods directly. Terminals are not run by the app: it is a client of `dat remote serve`'s
local socket, which owns the tmux sessions and PTYs ([05-remote-and-relay.md](05-remote-and-relay.md)).

The same frontend and the same Rust crate also build the Android app (`VITE_MOBILE=1`,
`phone.rs`, `phone_core.rs`, `Mobile.tsx`, `Connect.tsx`). That build is covered in
[05-remote-and-relay.md](05-remote-and-relay.md). This page mentions it only where code is shared.

```mermaid
flowchart LR
  dev(("Developer"))
  web["Webview: React UI (app/src)"]
  be["Tauri backend (desktop.rs, commands.rs, terms.rs)"]
  api["dat-api crate (Host)"]
  cli["dat CLI, one process per call"]
  db[("data/state.db")]
  files[("data/jobs, data/cache, logs")]
  serve["dat serve (orchestrator)"]
  rserve["dat remote serve (local.sock, tmux)"]
  tray["Tray icon and desktop notifications"]
  dev --> web
  dev --> tray
  web -- "invoke / Channel" --> be
  be -- "emit inbox-changed" --> web
  be --> api
  be -- "term_* over local.sock" --> rserve
  api -- "SQL reads, inbox writes" --> db
  api -- "spawn with --root" --> cli
  api --> files
  cli --> db
  serve --> db
  serve --> files
  be --> tray
```

## Concepts

| Term | Meaning in code |
|---|---|
| dat root | Folder with `data/`, `config/`, `profiles/`. Found by `Host::detect` ([`lib.rs:28`](../../crates/api/src/lib.rs#L28)): `DAT_ROOT`, then a deb/rpm install root, then the checkout the binary sits in, then the build checkout. |
| `Host` | `{root, bin}`: one dat root and the `dat` binary that serves it ([`lib.rs:20`](../../crates/api/src/lib.rs#L20)). The desktop keeps one in a `OnceLock` ([`desktop.rs:20`](../../app/src-tauri/src/desktop.rs#L20)). |
| Shared command | One of the 19 commands in `remote_commands!` ([`commands.rs:55`](../../app/src-tauri/src/commands.rs#L55)). Same name and arguments on desktop and phone, equal to `dat_remote::REMOTE_COMMANDS` minus `log_ui_error`. |
| `AppBackend` | Where shared commands go: `Local(Arc<Host>)` on the desktop, `Remote(PhoneCore)` on Android ([`commands.rs:10`](../../app/src-tauri/src/commands.rs#L10)). |
| App packages / features | `{tickets, coding, reviews, chat}` from `dat app-packages`. Decides which tabs show and which inbox items count ([`App.tsx:31`](../../app/src/App.tsx#L31)). |
| Workflow package | What a run uses (`team`, `opus-light`, installed ones), from `dat packages`. Picked in `StartButton` ([`Packages.tsx:95`](../../app/src/Packages.tsx#L95)). |
| Host choice | The machine a run goes to: `local` (this machine) or a worker name, from `dat hosts --json`. `""` is Default: no `--on` is sent and the profile default applies. Picked in `HostSelect` ([`Packages.tsx:46`](../../app/src/Packages.tsx#L46)), sent to `dat` as `--on=<host>` ([`cli.rs:95`](../../crates/api/src/cli.rs#L95)). |
| Issue / run | A row in `issues`. `kind` is `review` when `ctx.review` is an object, else `issue` ([`db.rs:218`](../../crates/api/src/db.rs#L218)). |
| Inbox item | An open row in `inbox`. Answered by setting `state='answered'` ([`db.rs:193`](../../crates/api/src/db.rs#L193)). |
| `inbox-changed` | Tauri event sent by the inbox watcher when the set of open items changes. The UI refreshes on it. |
| `settings-changed` | A DOM `window` event that Settings, Workers and the features hook use to reload after a save ([`Settings.tsx:21`](../../app/src/Settings.tsx#L21)). |
| Channel | `tauri::ipc::Channel`: a stream from Rust to the webview. Used by `chat`, `worker_setup`, `term_attach`. |
| Cache | Last result of `tickets` / `review_requests` in `data/cache/<profile>/<name>.json`, shown before the live call returns ([`cli.rs:16`](../../crates/api/src/cli.rs#L16)). |
| `POLL_MS` | UI poll interval: 3000 ms on the desktop, 20000 ms on the phone ([`util.tsx:10`](../../app/src/util.tsx#L10)). |

## Components

### Rust backend and dat-api

```mermaid
flowchart TB
  main["main.rs: main()"]
  lib["lib.rs: run()"]
  desk["desktop.rs: tray, watch_inbox, desktop-only commands"]
  cmds["commands.rs: AppBackend, remote_commands!, shared_handler!"]
  terms["terms.rs: Terms, TermConn, LocalConn, term_* commands"]
  ts["test_support.rs: recorder, closing, Tmux"]
  phone["phone.rs / phone_core.rs (Android, page 05)"]
  disp["dat_remote::server::dispatch"]
  client["dat_remote::client::Client (local socket)"]
  subgraph api["crates/api (dat-api)"]
    alib["lib.rs: Host, open, dat, dat_input, dat_json"]
    adb["db.rs: SQL on state.db"]
    acli["cli.rs: dat CLI wrappers, cache, logs, chat"]
    ajob["job.rs: job transcripts"]
    arev["review.rs: branch diff"]
    awatch["watch.rs: InboxWatch, hint"]
    atest["testing.rs: TestHost"]
  end
  main --> lib
  lib --> desk
  lib --> phone
  desk --> cmds
  desk --> terms
  desk --> alib
  desk --> awatch
  cmds --> disp
  disp --> adb
  disp --> acli
  disp --> ajob
  disp --> arev
  terms --> client
  ts -.-> terms
  adb --> alib
  acli --> alib
  ajob --> adb
  arev --> acli
  awatch --> adb
  awatch --> acli
```

### React component tree

```mermaid
flowchart TB
  mainx["main.tsx: Boundary, error hooks"]
  app["App.tsx: App"]
  mob["Mobile.tsx (VITE_MOBILE only, page 05)"]
  dapp["DesktopApp: useFeatures"]
  ws["Workspace: useWorkspace, nav tabs"]
  tk["Tickets"]
  tkd["TicketDetail, SendButton"]
  rv["Reviews"]
  ch["Chat"]
  chp["History, ModelPicker, SubscriptionPicker, McpPicker, Markdown, CodeBlock"]
  inb["InboxCard, Plan"]
  wf["Workflows, Flow"]
  us["Usage"]
  usc["QuotaChart, UsageChart"]
  cr["Credentials"]
  tm["Terminals"]
  tmv["NewTerminal, TermView, KeyRow"]
  st["Settings"]
  stc["Workers, RemoteSettings"]
  idt["IssueDetail"]
  idc["JobView, ReviewView, Findings, TimelineRow, MoveRun"]
  sb["StartButton, PackageSelect, HostSelect (Packages.tsx)"]
  hs["hosts.ts: hostOptions, hasChoice"]
  mainx --> app
  app --> dapp
  app --> mob
  dapp --> ws
  ws --> tk
  tk --> tkd
  ws --> rv
  ws --> ch
  ch --> chp
  ws --> inb
  ws --> wf
  ws --> us
  us --> usc
  ws --> cr
  ws --> tm
  tm --> tmv
  ws --> st
  st --> stc
  ws --> idt
  idt --> idc
  tkd --> sb
  rv --> sb
  ch --> sb
  inb --> sb
  idc --> sb
  sb --> hs
```

`Workspace` shows one tab or, when a run is open, `IssueDetail` in its place
([`App.tsx:121`](../../app/src/App.tsx#L121)). `Chat` stays mounted and is only hidden, so a
streaming reply survives a tab switch ([`App.tsx:164`](../../app/src/App.tsx#L164)). Tabs:
My tickets (always), Reviews (`reviews`), Chat (`chat`), Inbox and Workflows (`coding` or
`reviews`), Usage, Subscriptions, Terminals, Settings (always).

## Module reference

### app/src-tauri/src/main.rs, lib.rs

- `main` calls `dat_app_lib::run` ([`main.rs:4`](../../app/src-tauri/src/main.rs#L4)). Release builds on Windows get no console.
- `run` picks `desktop::run` or, on Android, `phone::run` ([`lib.rs:17`](../../app/src-tauri/src/lib.rs#L17)). `test_support` is built for tests and the `test-support` feature only.

### app/src-tauri/src/desktop.rs

Desktop only: tray, inbox notifications, and the commands a phone does not get.

- `host()`: the process-wide `Host::detect()` ([`desktop.rs:19`](../../app/src-tauri/src/desktop.rs#L19)).
- `open_url`: http(s) opens in the browser. `local://<repo>/pr/<id>` opens the sandbox PR page from `Host::local_pr_page` ([`desktop.rs:42`](../../app/src-tauri/src/desktop.rs#L42)).
- `open_config`: makes the profile's local file if missing, then opens it in the system editor ([`desktop.rs:89`](../../app/src-tauri/src/desktop.rs#L89)).
- `update_dat`: source checkouts only. Runs `setsid bash -lc 'exec scripts/update.sh'` detached, output to `data/update.log` ([`desktop.rs:98`](../../app/src-tauri/src/desktop.rs#L98)).
- `with_fingerprints`: adds `fingerprint` (from `dat_remote::noise::fingerprint`) to each device of `dat remote devices --json` ([`desktop.rs:178`](../../app/src-tauri/src/desktop.rs#L178)).
- `show_main`: show, unminimize and focus the `main` window ([`desktop.rs:188`](../../app/src-tauri/src/desktop.rs#L188)).
- `watch_inbox`: background loop, every 3 s, notifications, tray tooltip, `inbox-changed` ([`desktop.rs:197`](../../app/src-tauri/src/desktop.rs#L197)).
- `run`: builds the app. Manages `AppBackend::Local` and `AppTerms`, adds the notification, opener and autostart plugins, registers commands, sets up the tray, and hides the window on close ([`desktop.rs:221`](../../app/src-tauri/src/desktop.rs#L221)).

### app/src-tauri/src/commands.rs

- `AppBackend::call(name, args)`: on the desktop, `dat_remote::server::dispatch::dispatch(host, name, args)` ([`commands.rs:20`](../../app/src-tauri/src/commands.rs#L20)).
- `remote_commands!`: makes one `#[tauri::command]` per entry. Each packs its arguments into a JSON object by name and calls `AppBackend::call`. It also makes `SHARED` (the names) and `shared_handler!`, which is `generate_handler!` over the shared commands plus the extra ones passed in ([`commands.rs:33`](../../app/src-tauri/src/commands.rs#L33)).
- The 19 shared commands: [`commands.rs:55`](../../app/src-tauri/src/commands.rs#L55). `hosts` and `move_run` are new, and `submit_review` / `start_review` gained `head` / `host`, so a phone gets the machine choice and head-bound review posting through the same dispatch arms ([`dispatch.rs:51`](../../crates/remote/src/server/dispatch.rs#L51), [05-remote-and-relay.md](05-remote-and-relay.md)).

### app/src-tauri/src/terms.rs

The `term_*` commands and `Terms`, written once for desktop and phone.

- `TermConn` trait: `call`, `attach`, `input`, `resize`, `detach`, `events` ([`terms.rs:20`](../../app/src-tauri/src/terms.rs#L20)). Session calls never open a new link.
- `Terms<C>`: the connection plus `sessions: HashMap<u32, Arc<AtomicBool>>` (our "we detached it" flag per attachment) ([`terms.rs:33`](../../app/src-tauri/src/terms.rs#L33)).
  - `attach`: subscribes to host events first, attaches, records the session, and spawns `pump`. A failed send (webview gone) detaches the session ([`terms.rs:61`](../../app/src-tauri/src/terms.rs#L61)).
  - `reset`: detaches every session this app holds. Called by `Terminals.tsx` on mount, after a page reload ([`terms.rs:79`](../../app/src-tauri/src/terms.rs#L79)).
  - `input` / `resize` / `detach`: refused with `disconnected` for a session not in the map ([`terms.rs:89`](../../app/src-tauri/src/terms.rs#L89)).
- `pump`: forwards output as `{"data": <base64>}`, then once `{"closed": <reason>}`. The reason is the `term-detached` event's, else `detached` if we detached, else `disconnected`. It removes only its own map entry, because a restarted server may reuse the number ([`terms.rs:110`](../../app/src-tauri/src/terms.rs#L110)).
- `LocalConn`: one `dat_remote::client::Client` over `<root>/data/remote/local.sock`, made on the first call and again after it closes. Without a server: "the remote server isn't running: start `dat remote serve` …" ([`terms.rs:171`](../../app/src-tauri/src/terms.rs#L171)).
- How the commands map to the protocol: see the comment at [`terms.rs:229`](../../app/src-tauri/src/terms.rs#L229).

### app/src-tauri/src/test_support.rs

- `recorder()` and `closing()`: fake `send` callbacks that record messages, the second also signalling when `{closed}` went out ([`test_support.rs:13`](../../app/src-tauri/src/test_support.rs#L13)).
- `Tmux`: a tmux server on its own `-L` socket, killed and its socket file removed on drop ([`test_support.rs:45`](../../app/src-tauri/src/test_support.rs#L45)).

### app/src-tauri config: tauri.conf.json, Cargo.toml, capabilities

- `tauri.conf.json`: product `dev-agent-team`, identifier `io.github.stastkajan.dat`. One window `main`, 1000x720. Dev URL `http://localhost:1420` (`pnpm dev`), dist `../dist`. CSP `default-src 'self'`, `connect-src ipc: http://ipc.localhost`. Bundle target `deb`.
- `tauri.packages.conf.json`: release overlay. `deb` and `rpm`, `dat` as `externalBin`, and as resources `profiles/`, `prompts/`, `schemas/`, `packages/`, `images/`, `scripts/`, `config/agents.yaml`, `dat-proxy`, `dat-mcp`. Also installs `packaging/dat-serve.service` as a systemd user unit.
- `Cargo.toml`: crate `dat-app`, lib `dat_app_lib`. Non-Android targets also get `tray-icon`, `tauri-plugin-autostart`, `dat-api` and `dat-remote` with `server`. Android gets `tauri-plugin-barcode-scanner`. Feature `test-support`.
- `capabilities/default.json`: Linux, macOS and Windows; `core:default`, `notification:default`, `opener:default`. `capabilities/android.json`: `core:default`, `barcode-scanner:default`.

### Tauri command table

Desktop handler list: [`desktop.rs:229`](../../app/src-tauri/src/desktop.rs#L229). "Dispatch" means through `AppBackend::call` and `dat_remote::server::dispatch` to the `Host` method of the same name.

| Command | Args | What it does | Backing call |
|---|---|---|---|
| `inbox` | none | Open inbox items | Dispatch: `Host::inbox`, SQL `inbox` |
| `answer` | `id, text` | Answer an inbox item | Dispatch: `Host::answer`, UPDATE `inbox`, INSERT `events` |
| `issues` | none | All runs with cost and tokens | Dispatch: `Host::issues`, SQL `issues` and `events` |
| `creds` | none | Subscription state and quota | Dispatch: `Host::creds`, SQL `credentials` |
| `issue_detail` | `key` | One run: ctx, last 500 events, cost, models, quota | Dispatch: `Host::issue_detail` |
| `job` | `id, from` | Job input, result, transcript page from byte `from` | Dispatch: `Host::job`, `data/jobs/<id>/` |
| `review` | `key` | Branch diff and drafts for in-app review | Dispatch: `Host::review`, `git diff` in the worktree, `dat settings` |
| `submit_review` | `key, verdict, summary, comments, head?` | Your review verdict, with the PR head it was made on | Dispatch: `Host::submit_review`, INSERT `inbox` |
| `findings` | `key?` | Review findings of one run or all | Dispatch: `Host::findings`, SQL `findings` |
| `review_requests` | none | Open PRs where you are reviewer | Dispatch: `dat review-requests`, writes cache |
| `start_review` | `repo, id, package?, subagents?, claude?, codex?, instructions?, host?` | Start a review run | Dispatch: `dat review --package=… [--subagents] [--codex] [--no-claude] [--instructions=…] [--on=host] -- repo id` |
| `hosts` | `repo?, review?` | Machines a run can go to, and the default with its reason | Dispatch: `dat hosts --json [--review] [--repo=…]` |
| `connections` | `fresh?` | Each tracker/VC connection: auth (secret / CLI login / missing), status, whoami, scopes | Dispatch: `dat connections --json [--fresh]` |
| `move_run` | `key, host` | Move a run that has no work yet to another machine | Dispatch: `dat move --on=host -- key` |
| `stop_action` | `key` | Stop a run | Dispatch: `dat stop -- key` |
| `packages` | none | Workflow packages | Dispatch: `dat packages` |
| `app_packages` | none | Enabled app features | Dispatch: `dat app-packages` |
| `cached` | `name` | Last `tickets` or `review_requests` | Dispatch: `Host::cached`, `data/cache/<profile>/` |
| `log_ui_error` | `message` | Append a UI error | `Host::log_ui_error`, `data/app-ui-errors.log` |
| `open_url` | `url` | Open a link or a local PR page | Opener plugin, `Host::local_pr_page` |
| `tickets` | none | My tracker tickets with team state | `dat tickets --json`, writes cache |
| `ticket` | `key` | One ticket with comments | `dat ticket -- key` |
| `start_ticket` | `key, package?, subagents?, instructions?, host?` | Start a ticket run | `dat start --package=… [--subagents] [--instructions=…] [--on=host] -- key` |
| `start_chat` | `summary, conversation, package?, subagents?, instructions?, host?` | Hand a chat to the team, returns the new key | `dat start-chat --summary=… … [--on=host]`, conversation on stdin |
| `chat_providers` | none | Chat providers, models, subscriptions | `dat chat --providers` |
| `chat` | `request, onEvent` | Stream one chat reply | `dat chat`, request JSON on stdin, JSON lines out |
| `chat_stop` | none | Stop the running reply | `docker rm -f <container>`, `kill <pid>` |
| `settings` | none | Settings snapshot | `dat settings` |
| `settings_action` | `action, input` | `save`, `profile`, `reset`, `doctor`, `secret`, `install`, `remove`, `workers`, `workers-save`, `overlay` | `dat settings --action <a>`, input JSON on stdin |
| `worker_status` | none | Live status of all workers | `dat worker status --json` |
| `worker_check` | `name` | Test one worker | `dat worker check --json -- name` |
| `worker_setup` | `name, onEvent` | Stream worker setup | `dat worker setup --json -- name` |
| `open_config` | none | Open the local profile file | `Host::local_profile_file_ensured`, opener |
| `update_dat` | none | Update a source checkout | `setsid bash -lc 'exec scripts/update.sh'` |
| `refresh_creds` | none | Re-read subscription quota | `dat creds --refresh` |
| `mcp_status` | none | MCP servers and state | `dat mcp status --json` |
| `mcp_login_origins` | `server` | Origins an OAuth login would contact | `dat mcp login --origins-only -- server` |
| `mcp_login` | `server, origins, onUrl` | OAuth login for confirmed origins. Streams the sign-in URL to `onUrl` | `dat mcp login --yes-origins=… -- server`, stdout lines starting `http(s)://` |
| `mcp_add` | `name, url, auth, token` | Add an MCP server | `dat mcp add --auth <a> -- name url`, bearer token on stdin |
| `mcp_tools` | `server` | Tools a server offers | `dat mcp tools -- server` |
| `mcp_allow` | `server, tools` | Replace allowed tools (`!` = asserted read-only) | `dat mcp allow -- server tools…` |
| `usage` | `since` | Tokens and cost per model | `Host::usage`, SQL `events` |
| `usage_actions` | `since` | Per run and role | `Host::usage_actions`, SQL `events`, `issues` |
| `usage_series` | `since, bucket, offset` | Per-model time buckets | `Host::usage_series`, SQL `events` |
| `quota_series` | `since` | Quota readings | `Host::quota_series`, SQL `quota_samples` |
| `remote_devices` | none | Paired phones plus fingerprint | `dat remote devices --json` |
| `remote_pair` | none | New pairing code, expiry, QR SVG | `dat remote pair --json` |
| `remote_revoke` | `name` | Revoke a phone | `dat remote devices rm -- name` |
| `term_roots` | none | Folders a terminal may open in | Local socket call `term_roots` |
| `term_list` | none | Host terminals | Local socket call `term_list` |
| `term_creds` | none | Credentials for claude/codex terminals | Local socket call `term_creds` |
| `term_new` | `cwd, command?, title?, credential?` | New terminal | Local socket call `term_new` |
| `term_kill` | `id` | Close a terminal | Local socket call `term_kill` |
| `term_attach` | `id, cols, rows, onData` | Attach, stream output, returns the session number | `Terms::attach` |
| `term_input` | `session, data` | Text input | `Frame::Term` input |
| `term_input_bytes` | `session, bytes` | Raw bytes (xterm `onBinary`) | `Frame::Term` input |
| `term_resize` | `session, cols, rows` | Resize | Local socket call `term_resize` |
| `term_detach` | `session` | Detach | Local socket call `term_detach` |
| `term_reset` | none | Detach all of this app's sessions | `Terms::reset` |

### crates/api/src/lib.rs

- `Host::detect` / `new` / `with_bin` ([`lib.rs:28`](../../crates/api/src/lib.rs#L28)). `dat_bin` takes `target/release/dat`, then `target/debug/dat`, then `dat` next to the running executable (deb/rpm `/usr/bin`), then `dat` on PATH ([`lib.rs:92`](../../crates/api/src/lib.rs#L92)).
- `open`: opens `data/state.db` read-write without creating it, with a 5 s busy timeout. The error adds "(has `dat serve` run yet?)" ([`lib.rs:45`](../../crates/api/src/lib.rs#L45)).
- `dat` / `dat_input` / `dat_json`: run `<bin> --root <root> <args>` on a blocking thread, optionally with stdin. Error = stderr without a leading `Error: `. Calls of the form `dat settings …` with stdin hold one process-wide `SETTINGS_WRITE` lock, so two settings writes never overlap ([`lib.rs:58`](../../crates/api/src/lib.rs#L58)).
- `active_profile`: `DAT_PROFILE`, else `config/active_profile`, else `default` ([`lib.rs:84`](../../crates/api/src/lib.rs#L84)).
- `now()`: unix seconds ([`lib.rs:99`](../../crates/api/src/lib.rs#L99)).

### crates/api/src/db.rs

Reads and writes on `state.db`. The file comment notes that WAL makes concurrent use with `dat serve` safe on one machine.

| Function | Tables | Notes |
|---|---|---|
| `open_inbox(c)` ([`db.rs:150`](../../crates/api/src/db.rs#L150)) | `inbox` read | `state='open'` by `created_at`. Also used by `InboxWatch`. |
| `Host::inbox` ([`db.rs:184`](../../crates/api/src/db.rs#L184)) | `inbox` read | Wraps `open_inbox`. |
| `Host::answer` ([`db.rs:189`](../../crates/api/src/db.rs#L189)) | `inbox` update, `events` insert | Sets `answered`, `answered_at`, `answer_json` (trimmed text) only if still open, else "`<id>` is no longer open". Adds event `inbox_answered` `{id, via: "app"}`. |
| `Host::issues` ([`db.rs:208`](../../crates/api/src/db.rs#L208)) | `issues`, `events` read | Summary from `ctx.issue.summary` or `ctx.review.info.title`. Cost and tokens summed from `job_finished`. `kind` and `package` (default `team`) from ctx. |
| `Host::creds` ([`db.rs:242`](../../crates/api/src/db.rs#L242)) | `credentials` read | `exhausted_until` is returned as `until`. |
| `Host::issue_detail` ([`db.rs:267`](../../crates/api/src/db.rs#L267)) | `issues`, `events` read, `dat_core::quota::load` | Last 500 events (newest first). Adds per-job `quota` to `job_finished` events and sums the issue's quota, token and cost totals. Per model via `issue_models` ([`db.rs:167`](../../crates/api/src/db.rs#L167)). |
| `Host::submit_review` ([`db.rs:355`](../../crates/api/src/db.rs#L355)) | `issues` read, `inbox` insert | Verdict must be `approve`, `request_changes`, `comment` or `skip`. Without `head`, a PR review run (`ctx.review` is an object) is refused with "reload the review"; issue-track reviews have no head. Inserts an already-answered row `id=<key>-review-<now>` (suffixed through `dat_core::schema::insert_inbox_id` when that id is taken), `kind='review'`, `answer_json={verdict, summary, head, comments}`. `dat serve` reads it before the run's next step. |
| `Host::findings` ([`db.rs:387`](../../crates/api/src/db.rs#L387)) | `findings` read | All, or one `team_id`. |
| `Host::usage` ([`db.rs:412`](../../crates/api/src/db.rs#L412)) | `events` read | `json_each($.models)` of `job_finished` since `since`. |
| `Host::usage_actions` ([`db.rs:442`](../../crates/api/src/db.rs#L442)) | `events`, `issues` read | Grouped by `team_id` and `$.role`. |
| `Host::usage_series` ([`db.rs:474`](../../crates/api/src/db.rs#L474)) | `events` read | Buckets of at least 60 s, aligned with local `offset`. |
| `Host::quota_series` ([`db.rs:498`](../../crates/api/src/db.rs#L498)) | `quota_samples` read | Since `since`, plus each credential's last reading before it. |

### crates/api/src/cli.rs

The `dat` CLI wrappers, and the app's own files. All caller values reach argv as data: option values joined with `=`, positionals after `--` ([`cli.rs:82`](../../crates/api/src/cli.rs#L82)).

| Function | CLI call / files |
|---|---|
| `log_ui_error` ([`cli.rs:9`](../../crates/api/src/cli.rs#L9)) | Appends `[ts] msg` to `data/app-ui-errors.log` |
| `cached` ([`cli.rs:31`](../../crates/api/src/cli.rs#L31)), `save_cache` | `data/cache/<profile>/{tickets,review_requests}.json`. Other names give `None`. An odd profile name maps to `invalid-profile.json`. |
| `settings` ([`cli.rs:157`](../../crates/api/src/cli.rs#L157)) | `dat settings` |
| `settings_action` ([`cli.rs:161`](../../crates/api/src/cli.rs#L161)) | `dat settings --action <a>`, stdin = input JSON. Allow-listed actions only. |
| `worker_status` ([`cli.rs:171`](../../crates/api/src/cli.rs#L171)) | `dat worker status --json` |
| `worker_check` ([`cli.rs:176`](../../crates/api/src/cli.rs#L176)) | `dat worker check --json -- <name>`, name checked by `worker_name` |
| `worker_setup` ([`cli.rs:183`](../../crates/api/src/cli.rs#L183)) | `dat worker setup --json -- <name>`. Streams JSON lines, returns the `done` line. One setup per name at a time. stderr is drained, and its last 2 KiB go into the error (`setup_failure`). |
| `local_profile_file_ensured` ([`cli.rs:323`](../../crates/api/src/cli.rs#L323)) | Creates `config/local/<profile>/profile.yaml` as a comment plus `{}` with `create_new` |
| `local_pr_page` ([`cli.rs:341`](../../crates/api/src/cli.rs#L341)) | `data/local/prs/<repo>/<id>.html`, canonicalized, must stay under `data/local/prs` |
| `refresh_creds` ([`cli.rs:360`](../../crates/api/src/cli.rs#L360)) | `dat creds --refresh` |
| `tickets` ([`cli.rs:365`](../../crates/api/src/cli.rs#L365)) | `dat tickets --json`, saves cache |
| `ticket` ([`cli.rs:372`](../../crates/api/src/cli.rs#L372)) | `dat ticket -- <key>` |
| `review_requests` ([`cli.rs:377`](../../crates/api/src/cli.rs#L377)) | `dat review-requests`, saves cache |
| `start_review` ([`cli.rs:394`](../../crates/api/src/cli.rs#L394)) | `dat review --package=<p\|team> [--subagents] [--codex] [--no-claude] [--instructions=…] [--on=<host>] -- <repo> <id>` |
| `stop_action` ([`cli.rs:405`](../../crates/api/src/cli.rs#L405)) | `dat stop -- <key>` |
| `start_ticket` ([`cli.rs:411`](../../crates/api/src/cli.rs#L411)) | `dat start --package=… [--subagents] [--instructions=…] [--on=<host>] -- <key>`. Blank instructions and a blank host are dropped. |
| `start_chat` ([`cli.rs:421`](../../crates/api/src/cli.rs#L421)) | `dat start-chat --summary=… --package=… … [--on=<host>]`, conversation on stdin, stdout = new key |
| `on_arg` ([`cli.rs:95`](../../crates/api/src/cli.rs#L95)) | `--on=<host>` from a trimmed host, none when blank (Default) |
| `hosts` ([`cli.rs:430`](../../crates/api/src/cli.rs#L430)) | `dat hosts --json [--review] [--repo=<repo>]`. A blank repo adds no `--repo`. |
| `move_run` ([`cli.rs:438`](../../crates/api/src/cli.rs#L438)) | `dat move --on=<host> -- <key>`. A blank host fails with "Choose the machine…" and never runs `dat`. |
| `chat_providers` ([`cli.rs:445`](../../crates/api/src/cli.rs#L445)) | `dat chat --providers` |
| `chat` ([`cli.rs:454`](../../crates/api/src/cli.rs#L454)) | `dat chat`, request on stdin. Reads stdout JSON lines: `started` records the container in `CHAT`, `done` is the result, anything else goes to `on_event`. Keeps the last 8 KiB of stderr for the error. |
| `chat_stop` ([`cli.rs:498`](../../crates/api/src/cli.rs#L498)) | Takes `CHAT`, runs `docker rm -f <container>` if any, then `kill <pid>` |
| `remote_devices` / `remote_pair` / `remote_revoke` ([`cli.rs:508`](../../crates/api/src/cli.rs#L508)) | `dat remote devices --json`, `dat remote pair --json`, `dat remote devices rm -- <name>` |
| `mcp_status` / `mcp_login_origins` / `mcp_add` / `mcp_tools` / `mcp_allow` ([`cli.rs:522`](../../crates/api/src/cli.rs#L522)) | `dat mcp …`. A bearer token goes on stdin, never in argv. |
| `mcp_login` ([`cli.rs:552`](../../crates/api/src/cli.rs#L552)) | `dat mcp login --yes-origins=… -- <server>` spawned directly. Each stdout line starting `http(s)://` goes to `on_url` at once (the browser may not open). Error = stderr. |
| `app_packages` / `packages` ([`cli.rs:571`](../../crates/api/src/cli.rs#L571)) | `dat app-packages`, `dat packages` |

### crates/api/src/job.rs

- `Host::job(id, from)`: rejects ids with `/` or `..`. Reads `data/jobs/<id>/input.json` (capped at 1 MiB) and the newest `job_finished` event (plus its quota). Parses `stream.jsonl` from byte `from` ([`job.rs:110`](../../crates/api/src/job.rs#L110)).
- `entries(line)`: one stream line to UI entries (`init`, `text`, `thinking`, `tool`, `result`, `done`, `error`) for Claude `stream-json` and `codex exec --json`. Bodies are clipped at 4000 bytes ([`job.rs:55`](../../crates/api/src/job.rs#L55)).
- `read_stream`: at most 2000 entries and 4 MiB read per call. Returns `next` and `more`. A half-written last line waits for its newline, and a record over 1 MiB becomes an error entry without being parsed ([`job.rs:231`](../../crates/api/src/job.rs#L231)).

### crates/api/src/review.rs

- `Host::review(key)`: reads `issues.ctx` on a blocking thread and gets the diff from `diff_of`. The `provider` comes from `dat settings` repos. `drafts` come from `ctx.review.findings` or `ctx.self_review.findings`. Returns `head` (`ctx.review.head`, sent back by `submit_review`), `scope`, `since` (`ctx.review.since`) and `checkpoint` (`ctx.synced_sha` for scope `checkpoint`) ([`review.rs:56`](../../crates/api/src/review.rs#L56)).
- `diff_of`: always reads on this machine, never from an agent's worktree on a worker. Three scopes ([`review.rs:120`](../../crates/api/src/review.rs#L120)):
  - `pr`: a PR review with `ctx.source` (the checkout here). Full PR diff `merge_base..head` of the current pass via `dat_core::git::range_diff_cmd`. No head yet: "no code yet: the first review pass is being prepared".
  - `checkpoint`: a worker issue run. `<since>..ctx.synced_sha`, the last commit fetched back into `ctx.source`.
  - `worktree`: a local run. `git diff --no-color --no-ext-diff --no-textconv -U5 <since>...HEAD` in `ctx.worktree` through `dat_core::git::pinned_cmd` (`pr` when it is a review run without `ctx.source`).
  All are capped at 16 MiB by `bounded` ([`review.rs:167`](../../crates/api/src/review.rs#L167)).
- `since`: `pushed_sha`, else `base_sha`, so after a push only the new commits show ([`review.rs:150`](../../crates/api/src/review.rs#L150)).

### crates/api/src/watch.rs

- `InboxWatch::poll(host)`: calls `app_packages` (`dat app-packages`), then reads open items and keeps those whose issue is visible under the enabled features. Returns `{open, new, first, changed}`. A failed poll leaves the state alone ([`watch.rs:23`](../../crates/api/src/watch.rs#L23)). `dat remote serve` uses it too ([05-remote-and-relay.md](05-remote-and-relay.md)).
- `hint(kind)`: notification body per inbox kind ([`watch.rs:48`](../../crates/api/src/watch.rs#L48)).

### crates/api/src/testing.rs

- `TestHost::new`: a temp root with `data/state.db` created from `dat_core::schema::SCHEMA` and a fake `dat` path. Holds a global lock, so tests run one at a time, because a parallel exec of a script being written fails with ETXTBSY ([`testing.rs:18`](../../crates/api/src/testing.rs#L18)).
- `fake_dat`, `fake_dat_recording` + `argv`, `sql` ([`testing.rs:29`](../../crates/api/src/testing.rs#L29)).

### app/src/main.tsx, App.tsx

- `main.tsx`: `error` and `unhandledrejection` go to `log_ui_error`. `Boundary` shows the crash, logs it, and offers "Reset view settings and reload" (`localStorage.clear()`) ([`main.tsx:12`](../../app/src/main.tsx#L12)).
- `App`: lazy `Mobile` when `VITE_MOBILE` is set, else `DesktopApp` ([`App.tsx:21`](../../app/src/App.tsx#L21)).
- `useFeatures`: `app_packages`, reloaded on `settings-changed` ([`App.tsx:31`](../../app/src/App.tsx#L31)).
- `useWorkspace(features, withCreds)`: `inbox`, `issues` (only with `coding` or `reviews`) and `creds`, every `POLL_MS` and on `inbox-changed`. Drops issues and inbox items of disabled features. Sets `document.title` to `(n) dev-agent-team` ([`App.tsx:55`](../../app/src/App.tsx#L55)).
- `Workspace`: nav and screen switch ([`App.tsx:121`](../../app/src/App.tsx#L121)).
- `InboxCard`: renders body fields (`summary`, `questions`, `plan`, `reason`, `url`, `models`, `findings`). Buttons send fixed answers: `approve`, `retry`, `stop`, `seen`, `skip`, `post`, or the typed text ([`App.tsx:180`](../../app/src/App.tsx#L180)). A `host_wait` item (the run's worker is not answering) shows how long it waited and offers Retry, Stop, and, when `body.can_move`, a `HostSelect` plus Move that calls `move_run`. Otherwise it shows `body.move_blocked` ([`App.tsx:272`](../../app/src/App.tsx#L272)).

### app/src/Tickets.tsx, Reviews.tsx, Packages.tsx, Workflows.tsx

- `Tickets`: shows `cached("tickets")` first, then `tickets`. Client-side search, filters, sort. The view is saved in `localStorage["dat.tickets.view"]`. With `coding`, running ticket runs are listed above and active tickets sort first ([`Tickets.tsx:62`](../../app/src/Tickets.tsx#L62)). `SendButton` is shown when there is no active run ([`Tickets.tsx:228`](../../app/src/Tickets.tsx#L228)). `TicketDetail` calls `ticket` ([`Tickets.tsx:246`](../../app/src/Tickets.tsx#L246)).
- `Reviews`: shows `cached("review_requests")`, then `review_requests`. "Review with team" calls `start_review`. Running and finished review runs come from `issues` ([`Reviews.tsx:16`](../../app/src/Reviews.tsx#L16)).
- `usePackages`, `PackageSelect`, `StartButton`: `<dialog>` with package, subagents, Claude/Codex (single-agent review packages), host, and instructions ([`Packages.tsx:95`](../../app/src/Packages.tsx#L95)). `StartButton` takes an optional `repo` (Reviews passes the PR's repo) for the host list ([`Packages.tsx:95`](../../app/src/Packages.tsx#L95)).
- `useHosts(repo, review)`: `hosts` once per `repo` / `review` ([`Packages.tsx:34`](../../app/src/Packages.tsx#L34)). `HostSelect`: a "Host" `<select>` from `hostOptions`. Hidden when `hasChoice` is false (only this machine). `withDefault={false}` (moves) drops Default and starts at a disabled "Choose…" ([`Packages.tsx:46`](../../app/src/Packages.tsx#L46)).
- `Workflows`: one row per package and capability. The step lists `ISSUE`, `REVIEW`, `LIGHT_ISSUE`, `LIGHT_REVIEW` are hard-coded and kept in sync by hand with flow/ and review/. `ESCALATED`, `WAITING_QUOTA` and `WAITING_HOST` count under every row (`ANY`). Counts come from `issues` ([`Workflows.tsx:77`](../../app/src/Workflows.tsx#L77)).

### app/src/hosts.ts

- `HostRow` `{name, drain, reviews, unavailable?}` and `Hosts` `{default: {host, reason}, hosts}`: the shape of `dat hosts --json`.
- `hostOptions(hosts, capability, withDefault)`: the dropdown entries. With `withDefault`, first "Default (<host>)" with value `""` and the default's reason as title. Then one per host: `local` is "This machine (local)", a draining host is "(draining)" and disabled, one with `unavailable` (e.g. out-of-date images) is "(unavailable)", disabled, with the reason as title ([`hosts.ts:7`](../../app/src/hosts.ts#L7)).
- `hasChoice`: more than one host ([`hosts.ts:27`](../../app/src/hosts.ts#L27)).
- `capability` and `HostRow.reviews` are not used for the options, and `dat hosts --review` changes nothing (MANUAL §8): ticket and review lists are the same.

### app/src/IssueDetail.tsx, JobView.tsx, ReviewView.tsx, diff.ts, Findings.tsx

- `IssueDetail`: polls `issue_detail` every `POLL_MS` (the phone also on `inbox-changed`). "Stop action" calls `stop_action`. Sub-views Overview / Code review / Findings. The Overview "Host" row shows `ctx.host` (`local` is "this machine"), "· chosen" unless `ctx.host_choice` is `default`, and, while not `DONE`, either "stays on …" (the run has `ctx.worktree` or `ctx.worktree_intent`) or `MoveRun`. The older "Machine" row (`ctx.worker`, else "this laptop") is still shown below it. `TimelineRow` renders each event kind ([`IssueDetail.tsx:189`](../../app/src/IssueDetail.tsx#L189)).
- `MoveRun`: `HostSelect` without Default, then Move calls `move_run` and reloads the detail ([`IssueDetail.tsx:16`](../../app/src/IssueDetail.tsx#L16)).
- `JobView`: polls `job` with cursor `next`: again at once while `more`, every 2 s while running, then stops. Tabs transcript / input / output ([`JobView.tsx:22`](../../app/src/JobView.tsx#L22)).
- `ReviewView`: `review`, then `parseDiff`. Line and file comments, drafts prefilled from `drafts` (except `outside_diff`, shown apart by `OutsideDiff`; a draft with `source: "carried"` is not marked as the team's), and prev/next navigation. The toolbar says what the diff is from `scope`: the full PR diff at the team's current pass (and where an incremental pass began), the worker's last checkpoint, or only what came after the last push. Verdict buttons call `submit_review` with `head` from `review` ([`ReviewView.tsx:127`](../../app/src/ReviewView.tsx#L127)). Narrow phone layout with bottom sheets ([`ReviewView.tsx:46`](../../app/src/ReviewView.tsx#L46)).
- `parseDiff`: unified diff to files, hunks and lines with old/new numbers ([`diff.ts:19`](../../app/src/diff.ts#L19)).
- `Findings`: `findings`, grouped by repo ([`Findings.tsx:15`](../../app/src/Findings.tsx#L15)).

### app/src/Chat.tsx, markdown.ts

- `Chat`: provider, model, thinking, system prompt, chosen subscription, MCP servers and threads, all in `localStorage` `chat.*`. Up to 100 threads in `chat.threads` ([`Chat.tsx:30`](../../app/src/Chat.tsx#L30)). `run` streams through a `Channel` (`text`, `thinking`, `reset` events) into the last turn ([`Chat.tsx:94`](../../app/src/Chat.tsx#L94)). Esc or the stop button calls `chat_stop`. "Build & PR" calls `start_chat` with the conversation as markdown.
- `McpPicker`: `mcp_status`, login through `util.tsx` `mcpLogin`, `mcp_add`, `mcp_tools`. Each tool tick calls `mcp_allow` at once ([`Chat.tsx:402`](../../app/src/Chat.tsx#L402)). MCP is sent for the `claude` and `codex` providers.
- `CodeBlock`: a fenced block in a finished reply with language `dat-config:<file>` gets "Apply", which calls `settings_action` `overlay` `{file, content}` after a confirm; `dat-skill:<name>` gets "Save skill", which calls `settings_action` `skill` `{name, content}` (`proposal` [`Chat.tsx:531`](../../app/src/Chat.tsx#L531), [`Chat.tsx:540`](../../app/src/Chat.tsx#L540)).
- `SkillsPicker` ([`Chat.tsx:368`](../../app/src/Chat.tsx#L368)): lists `chat_skills`; every skill is on, the checkboxes keep a `skillsOff` list (localStorage `chat.skillsOff`) sent as `skills_off`. Claude only. See [07-config-chat-mcp.md](07-config-chat-mcp.md) for the backend.
- `markdown.ts`: `blocks` and `inline`, a small markdown subset that tolerates half-streamed text ([`markdown.ts:15`](../../app/src/markdown.ts#L15)).

### app/src/Settings.tsx, Workers.tsx, workers.ts, RemoteSettings.tsx

- `Settings`: `settings`, `settings_action doctor`, `mcp_status`. Sections Workspace, Packages, Secrets, Repositories, Workers, Remote ([`Settings.tsx:29`](../../app/src/Settings.tsx#L29)). Form fields (tracker, app packages, `review_auto`, repos) only edit local state (`patch` sets `dirty`). "Save changes" sends `save`. Other buttons apply at once: profile switch, reset, secret save or remove, package install or remove ([`Settings.tsx:89`](../../app/src/Settings.tsx#L89)). The Connections list calls `connections` (dat's cached test; "Test again" passes `fresh`). "Update now" calls `update_dat` ([`Settings.tsx:159`](../../app/src/Settings.tsx#L159)).
- `Workers`: stays mounted while hidden. `settings_action workers` / `workers-save` (with the file's `revision`). `worker_status` on show and every 30 s, `worker_check`, and `worker_setup` streamed into a log ([`Workers.tsx:84`](../../app/src/Workers.tsx#L84)).
- `workers.ts`: `parseSsh` and `checkWorker` mirror `profile::Worker::check` and share a cases file with the Rust test. The name `local` is reserved for this machine ([`workers.ts:68`](../../app/src/workers.ts#L68)).
- `RemoteSettings`: `remote_devices`, `remote_pair` (QR shown as a data-URL `<img>`, countdown, `remote_devices` every 3 s while the code is valid), `remote_revoke`, `open_config` ([`RemoteSettings.tsx:17`](../../app/src/RemoteSettings.tsx#L17)).

### app/src/Credentials.tsx, Usage.tsx, UsageChart.tsx, QuotaChart.tsx

- `Credentials`: rows from `creds` (passed in from `useWorkspace`) plus token keys from `settings`. Claude ids map to `CLAUDE_TOKEN_<ID>` and Codex to `CODEX_TOKEN_<ID>`. Add, replace and remove go through `settings_action secret`. "Refresh now" calls `refresh_creds` ([`Credentials.tsx:24`](../../app/src/Credentials.tsx#L24)).
- `Usage`: `usage`, `usage_series`, `quota_series`, `usage_actions` every 10 s. Range 24 h / 7 d / 30 d / all. Chart kind saved in `localStorage["dat.usage.kind"]` ([`Usage.tsx:34`](../../app/src/Usage.tsx#L34)).
- `UsageChart`: SVG stacked bars or lines per model. `QuotaChart`: step lines per credential window. `quotaByModel` splits window rises across models by cost share ([`QuotaChart.tsx:158`](../../app/src/QuotaChart.tsx#L158)).

### app/src/Terminals.tsx

- `Terminals`: `term_reset` once on mount, then `term_list` every 5 s, one tab per terminal ([`Terminals.tsx:36`](../../app/src/Terminals.tsx#L36)).
- `NewTerminal`: `term_roots` fills the folder list. Presets Shell / claude / codex / dat status. `term_creds` is fetched when the command starts with `claude` or `codex`, then `term_new` ([`Terminals.tsx:87`](../../app/src/Terminals.tsx#L87)).
- `TermView`: xterm with fit and web-links addons. `term_attach` with a Channel. Input is queued and sent one call at a time (`term_input` / `term_input_bytes`). `term_resize` on resize, `term_detach` on unmount. Always a dark theme ([`Terminals.tsx:176`](../../app/src/Terminals.tsx#L176)). `KeyRow` is the phone's extra keys.

### app/src/util.tsx, types.ts, Mobile.tsx, Connect.tsx, styles.css

- `util.tsx`: `MOBILE`, `POLL_MS`, `useNarrow`, `ago`, `until`, `num`, `time`, and the `Link`, `ModelUsage`, `QuotaUsed`, `Runs` components ([`util.tsx:48`](../../app/src/util.tsx#L48)). `mcpLogin(server, onUrl)`: `mcp_login_origins`, a confirm, then `mcp_login` with a Channel for the sign-in URL; false when declined. `LoginUrl` shows that URL with open and copy buttons while the login waits ([`util.tsx:74`](../../app/src/util.tsx#L74)). Used by Chat and Settings.
- `types.ts`: hand-written TS copies of `InboxItem`, `Issue`, `Cred`, `Event` and `IssueDetail` from `crates/api/src/db.rs`.
- `Mobile.tsx`, `Connect.tsx`: the Android shell (connection gate, bottom tabs). They reuse `InboxCard`, `useWorkspace`, `IssueDetail`, `Reviews`, `Workflows` and `Terminals`. See [05-remote-and-relay.md](05-remote-and-relay.md).
- `styles.css`: CSS variables for light and dark (`prefers-color-scheme`), series colors for charts, a fixed dark terminal, and phone rules under `.mobile`.

### app/package.json, app/scripts, scripts/install-desktop.sh, scripts/update.sh

- `package.json`: `dev` (vite on 1420), `build` (`tsc && vite build`), `dev:mobile` / `build:mobile`, `tauri`, and `check`, which bundles four modules with esbuild and runs the node asserts in `app/scripts/`. Dependencies: React 19, `@tauri-apps/api` 2, xterm 6, opener and barcode-scanner plugins.
- `app/scripts/markdown-check.mjs`, `quota-check.mjs`, `workers-check.mjs`: assert-based checks of `markdown.ts`, `quotaByModel` and `checkWorker` (the last against `crates/dat/tests/fixtures/workers/cases.json`).
- `app/scripts/hosts-check.mjs`: asserts `hostOptions` labels, values, disabled and titles (Default, this machine, draining, unavailable, no Default for a move) and `hasChoice` ([`hosts-check.mjs:2`](../../app/scripts/hosts-check.mjs#L2)).
- `scripts/install-desktop.sh`: writes `~/.local/share/applications/dat-app.desktop` and the `dat-serve.service` user unit, both through `bash -lc` so the login PATH applies. Enables the unit. `--uninstall` removes both ([`install-desktop.sh:1`](../../scripts/install-desktop.sh#L1)).
- `scripts/update.sh`: see [Update and reload](#update-and-reload).

## Flows

### App startup

```mermaid
sequenceDiagram
  participant OS as Desktop session
  participant R as desktop.rs run
  participant H as Host
  participant T as Tray
  participant W as Webview
  participant B as watch_inbox task
  OS->>R: start dat-app
  R->>H: Host::detect, find root and dat binary
  R->>R: Terms::new with LocalConn to data/remote/local.sock, no connect yet
  R->>R: manage AppBackend::Local, plugins, invoke_handler
  R->>R: setup: enable autostart (release builds only)
  R->>T: TrayIconBuilder main, menu Open and Quit
  R->>B: spawn watch_inbox
  R->>W: open window main, load index.html
  W->>W: main.tsx installs error hooks, renders Boundary and App
  W->>R: invoke app_packages
  R->>H: dispatch app_packages, dat app-packages
  H-->>W: features
  W->>W: Workspace mounts, useWorkspace starts polling
```

Closing the window hides it (`prevent_close`). Only the tray's Quit exits
([`desktop.rs:263`](../../app/src-tauri/src/desktop.rs#L263)). A left click on the tray icon or
"Open" calls `show_main`. Autostart is off in debug builds because they need the Vite server
([`desktop.rs:238`](../../app/src-tauri/src/desktop.rs#L238)).

### DB polling, watch and UI refresh

```mermaid
flowchart TB
  subgraph rust["Rust: watch_inbox, every 3 s"]
    p1["InboxWatch::poll"] --> p2["dat app-packages"]
    p2 --> p3["open_inbox and issues on state.db"]
    p3 --> p4{"open ids changed?"}
    p4 -- "yes" --> p5["emit inbox-changed, set tray tooltip"]
  end
  subgraph ui["Webview: useWorkspace"]
    u1["setInterval POLL_MS 3000"] --> u3["invoke inbox, issues, creds"]
    u2["listen inbox-changed"] --> u3
    u3 --> u4["filter by features, setState"]
    u4 --> u5["tabs, badge, document.title"]
  end
  p5 --> u2
```

The UI polls whether or not the watcher fires. The event only makes the update immediate. Other
screens poll on their own timers: `IssueDetail` every `POLL_MS`, `JobView` every 2 s while a job
runs, `Usage` every 10 s, `Terminals` every 5 s, `Workers` every 30 s while shown. Refs:
[`watch.rs:23`](../../crates/api/src/watch.rs#L23), [`App.tsx:55`](../../app/src/App.tsx#L55).

### Notifications

```mermaid
flowchart LR
  a["poll result"] --> b{"first successful poll and open not empty?"}
  b -- "yes" --> c["notify: n item(s) waiting for you"]
  a --> d["for each new item"]
  d --> e["notify: title = item.title, body = hint(kind)"]
  a --> f{"changed?"}
  f -- "yes" --> g["emit inbox-changed, tray tooltip: n waiting"]
```

The first poll shows one summary instead of a notification per item in the backlog. A first
poll that fails does not count as the first. Only items of enabled features count. Refs:
[`desktop.rs:197`](../../app/src-tauri/src/desktop.rs#L197), [`watch.rs:48`](../../crates/api/src/watch.rs#L48).

### Starting a run from Tickets

```mermaid
sequenceDiagram
  participant U as User
  participant TK as Tickets SendButton
  participant SB as StartButton dialog
  participant R as Tauri start_ticket
  participant H as Host::start_ticket
  participant D as dat start
  participant DB as state.db
  U->>TK: Send to dev team
  TK->>SB: showModal
  SB->>R: invoke packages and hosts, via dispatch
  U->>SB: pick package, subagents, host, instructions, Start
  SB->>R: invoke start_ticket with key and selection
  R->>H: start_ticket
  H->>D: dat start --package=p --subagents --instructions=t --on=h -- KEY
  D->>DB: create or restart the issue
  D-->>H: exit 0 or stderr
  H-->>SB: ok or error text in dialog
  SB->>TK: onSent, reload tickets
```

The selection also carries `claude` and `codex`. `start_ticket` has no such arguments and they
are ignored. Host Default (`""`) sends no `--on`. Within 3 s the run appears under "Running" from
`issues`. Refs: [`Tickets.tsx:228`](../../app/src/Tickets.tsx#L228), [`cli.rs:411`](../../crates/api/src/cli.rs#L411).
Starting a review is the same through `start_review`, with the PR's repo narrowing the host list
([`Reviews.tsx:16`](../../app/src/Reviews.tsx#L16)). "Build & PR" in Chat goes through `start_chat`.
What `dat` does with `--on` and `dat move`: [04-workers.md](04-workers.md), [01-orchestrator.md](01-orchestrator.md).

### Choosing the machine (HostSelect)

```mermaid
flowchart TB
  a["HostSelect mounts with capability, repo, withDefault"] --> b["useHosts: invoke hosts with repo and review"]
  b --> c["dat hosts --json [--review] [--repo=r]"]
  c --> d{"error?"}
  d -- "yes" --> e["show Hosts: error"]
  d -- "no" --> f{"hasChoice: more than one host?"}
  f -- "no" --> g["render nothing, value stays empty = Default"]
  f -- "yes" --> h["hostOptions"]
  h --> i["Default (host), title = reason, only withDefault"]
  h --> j["local = This machine, draining or unavailable = disabled"]
  i --> k["user picks, onChange host"]
  j --> k
  k --> l{"where?"}
  l -- "StartButton" --> m["selection.host, start_ticket / start_review / start_chat, --on=host"]
  l -- "MoveRun or host_wait card" --> n["Move: invoke move_run, dat move --on=host -- key"]
```

A move is offered only before the run has work: `IssueDetail` hides it once `ctx.worktree` or
`ctx.worktree_intent` is set, and a `host_wait` inbox card shows it only with `body.can_move`.
`dat move` itself decides whether the move is allowed. Refs: [`Packages.tsx:46`](../../app/src/Packages.tsx#L46),
[`hosts.ts:7`](../../app/src/hosts.ts#L7), [`IssueDetail.tsx:16`](../../app/src/IssueDetail.tsx#L16),
[`App.tsx:272`](../../app/src/App.tsx#L272), [`cli.rs:438`](../../crates/api/src/cli.rs#L438).

### Answering an inbox item

```mermaid
sequenceDiagram
  participant U as User
  participant C as InboxCard
  participant B as shared command answer
  participant DP as dispatch
  participant H as Host::answer
  participant DB as state.db
  participant S as dat serve
  U->>C: type text or press Approve, Retry, Stop, Dismiss, Skip, Post
  C->>B: invoke answer with id and text
  B->>DP: AppBackend::call
  DP->>H: answer on a blocking thread
  H->>DB: UPDATE inbox SET state answered WHERE id and state open
  H->>DB: INSERT events inbox_answered via app
  H-->>C: ok, or id is no longer open
  C->>C: onDone, refresh workspace
  S->>DB: next tick reads the answer
```

Refs: [`App.tsx:180`](../../app/src/App.tsx#L180), [`db.rs:189`](../../crates/api/src/db.rs#L189).
How `dat serve` uses the answer: [01-orchestrator.md](01-orchestrator.md).

### Submitting a PR review from ReviewView

```mermaid
sequenceDiagram
  participant U as User
  participant RV as ReviewView
  participant H as Host
  participant G as git in worktree
  participant DB as state.db
  participant S as dat serve
  RV->>H: review with key
  H->>DB: SELECT ctx FROM issues
  H->>G: diff_of: PR pass, worker checkpoint or worktree diff, max 16 MiB
  H->>H: dat settings for the repo provider
  H-->>RV: diff, base, branch, drafts, pr_review, head, scope
  RV->>RV: parseDiff, prefill team drafts
  U->>RV: add, edit, remove comments, pick verdict
  RV->>H: submit_review with verdict, summary, comments, head
  H->>DB: PR review without head? refuse, reload
  H->>DB: INSERT inbox kind review, state answered, answer_json with head
  H-->>RV: ok, show what will be posted
  S->>DB: reads the review before the run's next step, posts only on that head
```

For a review run (`pr_review`) the buttons are Skip, Comment only, Approve, Request changes, and
there is no summary. For your own run before the PR (`LOCAL_REVIEW` / `PR_READY`) it is Approve
or Request changes with an overall comment. The diff is always read on this machine, so a run on
a worker can be reviewed too (scope `checkpoint` or `pr`). `head` is the PR head the app showed:
`dat serve` posts only on that head and keeps the submission until the posting outcome is saved
([01-orchestrator.md](01-orchestrator.md)). Refs: [`ReviewView.tsx:127`](../../app/src/ReviewView.tsx#L127),
[`review.rs:56`](../../crates/api/src/review.rs#L56), [`db.rs:355`](../../crates/api/src/db.rs#L355).

### Chat send and stream

```mermaid
sequenceDiagram
  participant U as User
  participant CH as Chat.tsx
  participant R as Tauri chat
  participant H as Host::chat
  participant D as dat chat process
  U->>CH: Enter
  CH->>CH: append user turn and empty assistant turn
  CH->>R: invoke chat with request and Channel onEvent
  R->>H: chat on a blocking thread
  H->>D: spawn dat chat, write request JSON to stdin
  D-->>H: started line with container
  H->>H: CHAT slot holds pid and container
  loop each stdout JSON line
    D-->>H: text or thinking delta, or reset
    H-->>CH: Channel message
    CH->>CH: append delta to last turn
  end
  D-->>H: done line with credential and cost
  H-->>CH: return done
  CH->>CH: meta line, save thread to localStorage
```

Stop: `chat_stop` takes the `CHAT` slot, removes the container with `docker rm -f` and kills the
pid. The call then fails with dat's stderr. The UI keeps what streamed and drops an empty reply.
The app never sees tokens or API keys; `dat chat` holds them
([07-config-chat-mcp.md](07-config-chat-mcp.md)). Refs: [`Chat.tsx:88`](../../app/src/Chat.tsx#L88),
[`cli.rs:454`](../../crates/api/src/cli.rs#L454).

### Settings save path

```mermaid
flowchart TB
  e1["edit tracker, app packages, review_auto, repos"] --> e2["patch: local state, dirty = true"]
  e2 --> e3["Save changes"]
  e3 --> r1["run save: invoke settings_action save"]
  i1["Switch profile, Reset, Secret Save or Remove, Install, Remove package"] --> r1b["run with that action, applies at once"]
  t1["Chat MCP tool tick"] --> t2["invoke mcp_allow at once"]
  w1["Workers: Save workers, Drain"] --> w2["settings_action workers-save with revision"]
  r1 --> d1["Host::settings_action"]
  r1b --> d1
  w2 --> d1
  d1 --> d2["SETTINGS_WRITE lock, dat settings --action a, input JSON on stdin"]
  d2 --> d3["new settings JSON"]
  d3 --> s1["setData, notice"]
  s1 --> s2["dispatch window settings-changed"]
  s2 --> s3["useFeatures reloads app_packages, tabs change"]
  s2 --> s4["Workers reloads if not dirty"]
```

The general form is not instant: tracker, app packages, `review_auto` and repos wait for "Save
changes". While it is dirty, profile switch and "Test connections" are disabled. Actions with
their own button, and MCP tool ticks, apply at once. The chat "Apply" of a `dat-config:` block
(`overlay`) saves at once but does not send `settings-changed`. `dat serve` takes saved settings
after its current steps. Refs: [`Settings.tsx:74`](../../app/src/Settings.tsx#L74),
[`lib.rs:58`](../../crates/api/src/lib.rs#L58), [`Workers.tsx:148`](../../app/src/Workers.tsx#L148).

### Terminals: tmux on the host to xterm

```mermaid
sequenceDiagram
  participant X as TermView xterm
  participant C as term_* commands
  participant T as Terms
  participant L as LocalConn Client
  participant S as dat remote serve
  X->>C: term_reset on mount of Terminals
  X->>C: term_attach with id, cols, rows, Channel
  C->>T: attach
  T->>L: events, connect local.sock if needed
  T->>L: term_attach
  L->>S: attach request
  S-->>L: session number, then Term frames
  T->>T: sessions map insert, spawn pump
  T-->>X: session number
  loop output
    S-->>L: output bytes
    L-->>T: mpsc chunk
    T-->>X: data base64, term.write
  end
  X->>C: term_input or term_input_bytes, one call at a time
  C->>T: input, only for a held session
  T->>L: Term frame input
  X->>C: term_detach on unmount
  S-->>T: term-detached event and end of stream
  T-->>X: closed with reason
```

The PTY and tmux are on the server side (`crates/remote/src/server/{term,pty}.rs`). The app only
holds an attachment. Without `dat remote serve`, every `term_*` call fails with the "start `dat
remote serve`" message. A closed view shows "Detached (reason)" and a Reattach button. Refs:
[`terms.rs:61`](../../app/src-tauri/src/terms.rs#L61), [`Terminals.tsx:176`](../../app/src/Terminals.tsx#L176).
Server side and agent terminals: [05-remote-and-relay.md](05-remote-and-relay.md),
[03-stacks-and-boxes.md](03-stacks-and-boxes.md).

### Job transcript polling

```mermaid
flowchart LR
  a["JobView poll"] --> b["invoke job with id and from = next"]
  b --> c["Host::job: input.json, job_finished event, read_stream"]
  c --> d["append entries, next = j.next"]
  d --> e{"more?"}
  e -- "yes" --> a
  e -- "no" --> f{"finished?"}
  f -- "no, wait 2 s" --> a
  f -- "yes" --> g["stop"]
```

Refs: [`JobView.tsx:22`](../../app/src/JobView.tsx#L22), [`job.rs:110`](../../crates/api/src/job.rs#L110).

### Update and reload

```mermaid
sequenceDiagram
  participant U as User
  participant ST as Settings Update now
  participant R as update_dat
  participant SH as scripts/update.sh
  participant SY as systemd user units
  participant A as dat-app
  U->>ST: Update now
  ST->>R: invoke update_dat
  R->>R: require .git and scripts/update.sh
  R->>SH: setsid bash -lc exec scripts/update.sh, log data/update.log
  R-->>ST: log path, notice
  SH->>SH: git pull --ff-only when an upstream exists
  SH->>SH: cargo build --release --locked
  SH->>SH: pnpm install, pnpm tauri build --no-bundle
  SH->>SH: docker build images whose sources changed or are missing
  SH->>SH: wait while containers with label dat.job run, unless --now
  SH->>SY: restart dat-serve, restart dat-remote if active
  SH->>A: pkill -x dat-app, then setsid start target/release/dat-app
```

`setsid` puts the script in its own session, so killing the app does not kill the script. An
installed package (no `.git`) gets "install the new release package instead". Refs:
[`desktop.rs:98`](../../app/src-tauri/src/desktop.rs#L98), [`update.sh:1`](../../scripts/update.sh#L1).

## Data

### state.db tables the app uses

Schema: `dat_core::schema::SCHEMA` ([01-orchestrator.md](01-orchestrator.md)).

| Table | Columns read | Written by the app |
|---|---|---|
| `inbox` | `id, team_id, kind, title, body_json, state, created_at` | `answer`: `state, answered_at, answer_json`. `submit_review`: new row with `kind='review'`, `state='answered'`, `answer_json` `{verdict, summary, head, comments}`. |
| `issues` | `key, state, prev_state, repo, created_at, updated_at, ctx` | no (`move_run` goes through `dat move`) |
| `events` | `seq, ts, kind, team_id, job_id, json` (`$.cost_usd`, `$.tokens.*`, `$.models`, `$.role`) | `answer`: `inbox_answered` row |
| `credentials` | `id, state, five_hour, seven_day, five_hour_reset, seven_day_reset, observed_at, exhausted_until` | no |
| `findings` | `id, team_id, repo, source_role, status, verdict_severity, json` | no |
| `quota_samples` | `ts, credential_id, five_hour, seven_day, five_hour_reset, seven_day_reset` | no |

`ctx` fields the UI reads: `issue.{summary,description,url}`, `review.{info.title,findings,head,merge_base,since}`,
`self_review.findings`, `package.{id,version,subagents,codex,claude}`, `repo`, `branch`,
`worktree`, `worktree_intent`, `worker`, `host`, `host_choice`, `source`, `synced_sha`, `pr.url`, `pr_body`, `base_sha`, `pushed_sha`, `plan`, `chunk_idx`,
`chunk_step`, `acceptance`, `answers`, `note`. Per-job quota comes from `dat_core::quota::load`.

### Files

| Path | Use |
|---|---|
| `data/state.db` | Read and write as above. Never created by the app. |
| `data/jobs/<id>/input.json`, `stream.jsonl` | Job view |
| `data/cache/<profile>/tickets.json`, `review_requests.json` | Instant lists |
| `data/app-ui-errors.log` | Webview errors |
| `data/update.log` | Output of `update_dat` |
| `data/local/prs/<repo>/<id>.html` | Sandbox PR pages for `local://` links |
| `data/remote/local.sock` | Terminals, via `dat remote serve` |
| `config/active_profile`, `DAT_PROFILE` | Active profile |
| `config/local/<profile>/profile.yaml` | Opened by `open_config`, created as `{}` if missing |
| `~/.local/share/applications/dat-app.desktop`, `~/.config/systemd/user/dat-serve.service` | `install-desktop.sh` |

### localStorage (webview)

| Key | Content |
|---|---|
| `dat.tickets.view` | Ticket search, filters, sort |
| `dat.usage.kind` | `bars` or `lines` |
| `chat.provider`, `chat.model`, `chat.thinking`, `chat.system` | Composer settings |
| `chat.credentials`, `chat.mcp` | Chosen subscription per provider, MCP servers on |
| `chat.threads`, `chat.current` | Chat history (max 100 threads), open thread |

The crash screen's reset clears all of it, chat history included.

## Limits and failure modes

- **No `dat serve` yet**: every DB call fails with "`data/state.db`: … (has `dat serve` run yet?)" ([`lib.rs:46`](../../crates/api/src/lib.rs#L46)).
- **Process cost of polling**: the watcher runs `dat app-packages` every 3 s. The UI runs `inbox`, `issues` and `creds` every 3 s, plus `issue_detail` while a run is open. Each is a SQLite open with a 5 s busy timeout. A locked DB shows as an error banner until the next good poll.
- **One chat at a time**: `CHAT` is one global slot. A second reply started meanwhile overwrites it, and `chat_stop` then stops only the newer one ([`cli.rs:154`](../../crates/api/src/cli.rs#L154)).
- **Review reads this machine only**: a worker run shows its last checkpoint fetched back here (`ctx.synced_sha`), so commits not yet checkpointed are missing. Without `ctx.source` or a pinned head: "no code yet …". A diff over 16 MiB is refused.
- **Review head**: a PR review submitted without `head` (an older app or phone build) is refused with "reload the review"; nothing is stored.
- **Host list** is fetched once per dialog open. A worker that starts draining while the dialog is open still shows as selectable; `dat` then decides.
- **Transcripts** are paged: 4 MiB and 2000 entries per call, 1 MiB per line, 4000 bytes per shown body.
- **Worker setup**: one at a time per worker name. Worker names are limited to `[A-Za-z0-9_-]{1,128}` before they reach argv.
- **Terminals** need `dat remote serve` with terminals enabled. Session numbers are per link: after a server restart, old sessions answer `disconnected`.
- **Update** works only in a source checkout with `setsid`, `bash`, `cargo`, `pnpm` and `docker` on the login PATH. It restarts the app with `pkill -x dat-app`.
- **Autostart** is registered only by release builds. Running a release build rewrites the login entry to that binary.
- **Settings**: the general form has a Save button, and unsaved edits are lost when you leave the tab (Settings unmounts; Workers does not). Workers saves carry the file `revision`, so a concurrent edit makes the save fail with a reload hint.
- **Types** in `types.ts` and in each screen are hand-written. A changed `dat … --json` shape breaks the UI at run time, not at build time.
- **Bundle**: `tauri.conf.json` builds `deb` only. Releases use `tauri.packages.conf.json` for `deb` and `rpm`. Desktop capabilities list macOS and Windows, but `update_dat` and the scripts are Linux-only.
- **`open_url`** accepts only `http(s)://` and `local://<repo>/pr/<digits>`. Pages that resolve outside `data/local/prs` are refused.

## Tests

| Where | What | Run |
|---|---|---|
| `crates/api/src/lib.rs` tests | missing DB message, `dat` argv/stderr/stdin handling, active profile | `cargo test -p dat-api` |
| `crates/api/src/db.rs` tests | answer once, issue cost sums, verdict check, PR review needs a head and keeps the one shown, two reviews in one second both land, usage by model | same |
| `crates/api/src/cli.rs` tests | cache names, worker name and profile checks, setup failure text, exact argv for start/review/stop/ticket/start-chat/hosts/move/remote/mcp (`--on` trimmed, blank dropped, blank move never runs), option-like values stay data, setup streaming, MCP login URL streaming and error, chat stderr flood and early exit, local PR page containment | same |
| `crates/api/src/job.rs` tests | Claude and Codex entries, cursor reads, page and budget caps, half lines, huge records | same |
| `crates/api/src/review.rs` tests | code needed, locked DB does not block the runtime, branch diff, incremental diff and drafts, head returned, worker run shows its checkpoint, PR review shows the pinned pass (incremental and not yet prepared), huge diff | same |
| `crates/api/src/watch.rs` tests | new items of enabled features only, failed polls keep state | same |
| `app/src-tauri/src/commands.rs` tests | `SHARED` equals `REMOTE_COMMANDS` minus `log_ui_error`, dispatch output equals the typed `Host` calls | `cargo test -p dat-app` |
| `app/src-tauri/src/desktop.rs` tests | device fingerprints | same |
| `app/src-tauri/src/terms.rs` tests | pump forwarding and close reasons, map cleanup, no server message, live tmux attach/detach/reset (skipped without tmux), client reconnect | same |
| `app/src-tauri/tests/phone_core.rs`, `remote_conn.rs` | phone core and phone terminals against an in-process host | see [05-remote-and-relay.md](05-remote-and-relay.md) |
| `app/scripts/*.mjs` | `markdown.ts`, `quotaByModel`, `checkWorker` against the shared Rust cases, `hostOptions` / `hasChoice` | `cd app && pnpm check` |
| `crates/remote/src/server/dispatch.rs` tests | `start_review` with and without `host`, `move_run`, `hosts` reach `dat` with the right argv | `cargo test -p dat-remote --features server` |
| `.claude/skills/dat-ui-screenshot` | Visual check: Vite on 5199, mocked `__TAURI_INTERNALS__` (commands, Channels), Playwright Chromium screenshots in dark and light at 1100x760 | manual, see the skill |

There are no React component tests. `pnpm build` (`tsc`) is the type check.

## Doc drift

- `docs/HOW_IT_WORKS.md` code map lists `app/src-tauri/src/main.rs` as "App backend: DB queries, `dat` calls, tray, notifications". `main.rs` is 4 lines. The backend is `desktop.rs`, `commands.rs` and `terms.rs`, and the DB and CLI logic is in `crates/api`.
- `app/src/types.ts` says it mirrors "the serde structs in src-tauri/src/main.rs". They are in `crates/api/src/db.rs`.
- `docs/MANUAL.md` §5 Subscriptions describes Claude subscriptions only ("one tiny Haiku call each"). The tab also adds and shows Codex (ChatGPT) subscriptions (`CODEX_TOKEN_*`).
- `docs/MANUAL.md` §5 has no Chat, Terminals or Settings entries. These are app tabs in code ([`App.tsx:121`](../../app/src/App.tsx#L121)).
- `docs/MANUAL.md` §5 Inbox table has no row for the `host_wait` item (Retry, Stop, Move), and §5 "Send to dev team" / "Review with team" do not mention the Host choice in the dialog. Both are described only in §8 "Choosing the machine".
- `docs/MANUAL.md` §4 describes updating only through `scripts/update.sh`. Settings → Workspace has an "Update now" button (`update_dat`), and the script also restarts `dat-remote` when it runs as a service.
