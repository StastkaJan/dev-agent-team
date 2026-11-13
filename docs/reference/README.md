# Code reference

How the code is put together, from the whole system down to single procedures.
User-facing docs stay where they are: [User manual](../MANUAL.md) (install, daily use),
[Features](../features/README.md) (what each feature does), [How it works](../HOW_IT_WORKS.md)
(short overview), [Architecture](../ARCHITECTURE.md) (design and rationale).
This reference describes the code as it is, with links to file and line.

## How to read it

Every page has the same layout, and every diagram has a level:

| Level | Shows | Where |
|---|---|---|
| L0 | The system as one box among people and external services | This page |
| L1 | One subsystem among its neighbours | Each page, `High level` |
| L2 | Modules inside one subsystem and how they call each other | Each page, `Components` |
| L3 | One procedure: a state machine, a request path, a loop | Each page, `Flows` |

Page sections: High level, Concepts, Components, Module reference, Flows, Data,
Limits and failure modes, Tests, Doc drift (where docs and code disagree).

## Pages

| # | Page | Code |
|---|---|---|
| 01 | [Orchestrator core (`dat serve`)](01-orchestrator.md) | `crates/dat/src/{main,flow,review,review_snapshot,host,executor,gates,pool,tracker,vcs,hosted_vcs,git,db,redact}.rs`, `crates/core` |
| 02 | [Agent runtime](02-agent-runtime.md): containers, egress, prompts, schemas, packages | `crates/dat/src/{runner,packages}.rs`, `crates/proxy`, `images/`, `prompts/`, `schemas/`, `packages/`, `config/agents.yaml` |
| 03 | [Stack boxes, agent shell, agent terminals](03-stacks-and-boxes.md) | `crates/dat/src/{stack,agent_term}.rs`, `crates/dat/src/boxshell/` |
| 04 | [LAN workers](04-workers.md) | `crates/dat/src/worker/` |
| 05 | [Remote access: phone, Noise channel, relay](05-remote-and-relay.md) | `crates/remote`, `crates/relay`, `crates/dat/src/remote_cli.rs`, `app/src-tauri/src/phone*.rs` |
| 06 | [Desktop app and `dat-api`](06-desktop-app.md) | `app/src`, `app/src-tauri`, `crates/api` |
| 07 | [Configuration, profiles, settings, chat, MCP](07-config-chat-mcp.md) | `crates/dat/src/{config,settings,profile,chat,mcp}.rs`, `crates/mcp-gateway`, `profiles/` |
| 08 | [Peer repos and their sandboxing](08-peer-repos.md): multi-repo runs, read-only and writable peers | `crates/dat/src/peers.rs`, peer parts of `flow.rs`, `stack.rs`, `runner.rs`, `worker/` |

## High level

dev-agent-team (`dat`) runs a team of Claude agents on your machine. It takes a
tracker ticket assigned to you through triage, planning, tests-first
implementation, review and CI until only your review of the PR is left. It also
reviews PRs other people asked you to review, and drafts inline comments that
are posted only when you submit them.

Code drives, agents think. A Rust state machine (`dat serve`) owns every
transition, Git operation, gate run, PR and comment. Each agent call is one
short-lived Docker container running the Claude Code CLI. It gets a role prompt
and a JSON input, and must answer with JSON that matches the role's schema. It
holds no VCS or tracker credentials, and its network egress goes through an
allowlist proxy.

Everything else supports that loop: a desktop app to watch and steer it, a
phone app that reaches the desktop through an encrypted channel, LAN workers
that run jobs on other PCs, stack boxes that run a repo's docker compose
project for gates, and a gateway that gives agents scoped access to MCP servers.

### L0: system context

```mermaid
flowchart LR
  Dev(["You"])
  Phone(["Your phone"])
  subgraph DAT["dev-agent-team"]
    Core["dat serve, dat CLI, dat-app"]
  end
  Tracker["Tracker: Jira or local"]
  Hosts["PR hosts: GitHub, GitLab, Bitbucket, local"]
  Claude["Claude subscriptions and API"]
  LLMs["Other chat providers: OpenAI, Gemini, Ollama, ..."]
  MCP["MCP servers"]
  Relay["dat-relay (optional, internet)"]
  Worker["LAN worker PCs"]

  Dev -->|"inbox answers, reviews, settings"| Core
  Phone -->|"Noise channel"| Relay
  Relay --> Core
  Phone -.->|"LAN, direct"| Core
  Core <-->|"poll tickets, comment"| Tracker
  Core <-->|"push, PRs, CI status, review comments"| Hosts
  Core -->|"agent calls via egress proxy"| Claude
  Core -->|"chat"| LLMs
  Core -->|"via mcp-gateway"| MCP
  Core <-->|"ssh RPC"| Worker
```

### L1: processes and containers

```mermaid
flowchart TB
  subgraph Host["Your machine"]
    App["dat-app (Tauri + React)"]
    CLI["dat CLI (short-lived)"]
    Serve["dat serve (orchestrator loop)"]
    RemoteSrv["dat remote serve (phone server)"]
    DB[("data/state.db (SQLite)")]
    Files[("data/: jobs, worktrees, repos, cache")]
    subgraph Docker["Docker"]
      Agent["agent container, one per call"]
      Proxy["dat/proxy (egress allowlist)"]
      Gate["gate container"]
      Box["stack box (Sysbox, compose inside)"]
      Gw["dat/mcp gateway"]
    end
  end
  WorkerD["dat worker daemon (LAN PC)"]
  Ext["Tracker, PR hosts, Claude, MCP upstreams"]

  App -->|"reads"| DB
  App -->|"runs subcommands"| CLI
  CLI <--> DB
  Serve <--> DB
  Serve --> Files
  Serve -->|"docker run"| Agent
  Serve --> Gate
  Serve --> Box
  Agent --> Proxy --> Ext
  Agent --> Gw --> Ext
  Serve <-->|"tracker, VCS"| Ext
  Serve -.->|"ssh"| WorkerD
  RemoteSrv <--> DB
  RemoteSrv -->|"runs"| CLI
```

- `dat serve` is the only process that advances runs. It polls the tracker,
  steps each run, and runs up to `--max-jobs` (default 3) agent jobs at once.
- `dat <subcommand>` calls are short-lived. The app and the phone server use them
  for anything that needs credentials.
- The app reads `state.db` directly and writes inbox answers to it; `dat serve`
  picks them up on its next tick.

### Crates and binaries

```mermaid
flowchart LR
  core["dat-core (crates/core)"]
  api["dat-api (crates/api)"]
  remote["dat-remote (crates/remote)"]
  relay["dat-relay (crates/relay)"]
  dat["dat (crates/dat)"]
  mcp["dat-mcp (crates/mcp-gateway)"]
  proxy["dat-proxy (crates/proxy)"]
  app["dat-app (app/src-tauri)"]

  api --> core
  dat --> core
  dat --> api
  dat --> remote
  dat --> relay
  mcp --> core
  remote -.->|"optional"| api
  app --> api
  app --> remote
```

| Crate | Binary | Runs where |
|---|---|---|
| `crates/dat` | `dat` | Host: `serve`, CLI subcommands, `remote serve`. Worker PC: `worker daemon`, `worker rpc` |
| `crates/core` | (library) | Shared types: stream parsing, quota, MCP config, SQLite schema |
| `crates/api` | (library) | Read side shared by the app and the phone server: DB queries, `dat` CLI wrapper, job transcripts |
| `crates/proxy` | `dat-proxy` | `dat/proxy` container, egress allowlist |
| `crates/mcp-gateway` | `dat-mcp` | `dat/mcp` container, MCP access for agents |
| `crates/remote` | (library) | Noise channel, pairing, phone server and client |
| `crates/relay` | `dat-relay` | Internet host, forwards phone traffic when not on the LAN |
| `app/src-tauri` | `dat-app` | Desktop (and Android) app backend |

## End to end

### Ticket to PR

The cross-subsystem path of one ticket. Details: page 01 (states), 02 (agent
calls), 03 (gates in boxes), 04 (if pinned to a worker).

```mermaid
sequenceDiagram
  participant T as Tracker
  participant S as dat serve
  participant DB as state.db
  participant R as runner
  participant A as agent container
  participant G as gates or box
  participant H as PR host
  participant U as You (app)
  S->>T: poll my tickets
  S->>DB: new run, state DETECTED
  loop each state step
    S->>R: job for role, input JSON
    R->>A: docker run with mounts and egress
    A-->>R: stream-json, final JSON
    R-->>S: validated output, usage
    S->>DB: events, next state
  end
  S->>G: tests, lint, build
  G-->>S: pass or fail with output
  S->>H: push branch, open PR (draft if UAT)
  S->>H: poll CI
  S->>DB: inbox item PR ready
  U->>DB: read inbox
```

### PR review

```mermaid
sequenceDiagram
  participant H as PR host
  participant S as dat serve
  participant A as reviewer agents
  participant V as verifier agent
  participant U as You (app)
  S->>H: fetch PR, diff, CI status
  loop rounds until quiet or cap
    S->>A: one code_reviewer per lens, or gap_hunter
    A-->>S: candidate findings
    S->>V: each finding, fresh context
    V-->>S: real, relevant, severity
  end
  S->>U: drafted inline comments in inbox
  U->>S: edit and submit
  S->>H: post comments one by one
```

### Build and release

```mermaid
flowchart LR
  Src["source"] --> Test["cargo test (default members, headless)"]
  Src --> Img["docker images (images/)"]
  Src --> AppBuild["pnpm + tauri build"]
  Tag["git tag v*"] --> Rel[".github/workflows/release.yml"]
  Rel --> Art["tar.gz, deb, rpm"]
  Pkg["packages/** change"] --> PkgCI[".github/workflows/packages.yml"]
  PkgCI --> Check["dat package-check"]
```

`app/src-tauri` is a workspace member but not a default member, so `cargo test`
stays fast and does not need webkit (`Cargo.toml`).

## Repository layout

| Path | What |
|---|---|
| `crates/` | Rust crates, see table above |
| `app/` | Desktop app: `src/` React screens, `src-tauri/` Rust backend |
| `prompts/`, `schemas/` | Default role prompts and output schemas (page 02) |
| `config/agents.yaml` | Role defaults: model, tools, workspace mode, egress, timeouts |
| `packages/` | Workflow packages (`team`, `opus-light`) |
| `profiles/` | Team profiles: `profile.yaml`, `repos.yaml`, templates (page 07) |
| `images/` | Dockerfiles: agent base, box, proxy, egress, mcp |
| `scripts/` | Install, update, acceptance and e2e scripts |
| `tests/fixtures/` | Fixtures for integration tests |
| `.claude/skills/` | Project skills: package authoring, sandbox e2e, stack setup, UI screenshot |

## Bundle root at run time

`dat` finds its root from `--root` / `DAT_ROOT`, else
`~/.local/share/dev-agent-team` for a deb/rpm install, else the current
directory if it is one, else the checkout it was built in (`crates/dat/src/main.rs`).

```mermaid
flowchart TB
  Root["bundle root"]
  Root --> Env[".env (secrets, owner-only)"]
  Root --> Cfg["config/: active_profile, agents.yaml, local/ overlay"]
  Root --> Prof["profiles/"]
  Root --> Data["data/"]
  Data --> D1["state.db"]
  Data --> D2["jobs/ID: transcripts and outputs"]
  Data --> D3["worktrees/: per-run checkouts"]
  Data --> D4["repos/: managed clones"]
  Data --> D5["cache/PROFILE: CLI result cache"]
  Data --> D6["proxy/allow/KEY: per-job allowlists"]
  Data --> D7["mcp/: gateway config and certs"]
  Data --> D8["local/prs: local VCS"]
  Data --> D9["root-id, settings.lock"]
```

## Doc drift summary

Places where the user docs say something the code does not do. Each page's
`Doc drift` section has the details and refs.

- Ticket track: `CODE_REVIEW` goes straight to `LOCAL_REVIEW` or `PR_DRAFT`.
  `VERIFY` is never entered and `UAT` passes through, so ARCHITECTURE §3.2 UAT
  steps are not implemented. PRs are drafts only with UAT plus `draft_until_uat`.
  Every new PR comment sends the run back to planning, with no Haiku classification. ([01](01-orchestrator.md))
- The host does not validate agent output against the JSON schemas. The Claude
  CLI enforces `--json-schema`, and a prose answer gets one follow-up call.
  `qa`, `pentester`, `uat` and `curator` are configured but have no prompt or
  caller. ARCHITECTURE §4 mounts and keys differ. ([02](02-agent-runtime.md))
- Box state has more files than HOW_IT_WORKS lists. The agent shell socket
  moves to `data/b/<random>/` for long paths. ([03](03-stacks-and-boxes.md))
- Workers: the run flag is `--on`, not `--worker`. `WAITING_WORKER` does not exist. ([04](04-workers.md))
- Remote: only the host pings every 30 s. There is no LAN discovery, and relay
  setup is CLI-only. ([05](05-remote-and-relay.md))
- App: the backend is `desktop.rs`/`commands.rs`/`terms.rs`/`crates/api`, not
  `main.rs`. Some Settings sections use a Save button. MANUAL lacks the Chat,
  Terminals and Codex subscriptions. ([06](06-desktop-app.md))
- Config: containers can get API keys and Codex auth, not only the OAuth token.
  `mcp.yaml` edits do not trigger a serve reload. Some default profile keys are
  unread. ([07](07-config-chat-mcp.md))
- Peers: the spec's agents read peers only through `/refs`; jobs now also mount
  them read-only at `/peers/<repo>`, while the job input's note still says "no
  new mount". No refresh before verify. ([08](08-peer-repos.md))
