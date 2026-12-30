# 02. Containers, crates and dependency rules

## C4 containers

```mermaid
flowchart TB
  subgraph member["Member's machine"]
    ui["dat-app (Tauri + React): desktop UI"]
    serve["dat serve: orchestrator (state machine, scheduler, executors)"]
    db[("state.db (SQLite): runs, events, inbox, usage")]
    gw["MCP gateway: tools + knowledge access, holds their credentials"]
    proxy["Egress proxy: per-job allowlists"]
    rt["Runtimes: agent containers, boxes"]
    cu0["Compute daemon (local): tmux sessions"]
  end
  phone["dat mobile (same React UI)"]
  subgraph worker["Worker / shared machine"]
    cu["Compute daemon: tmux sessions, runtimes"]
    rtw["Runtimes"]
  end
  subgraph teamsrv["Team server"]
    org["org: members, machine tokens, scopes, audit"]
    relay["relay: connects apps and machines"]
    ks["knowledge server: AI assets, code RAG, facts, catalogue"]
    idx["indexer jobs"]
  end

  ui -- "api over local socket (Windows: into WSL2)" --> serve
  gw -- "dat debug tools (MCP, read-only) for chat" --> serve
  phone -- "relay (Noise)" --> relay
  relay --> serve
  serve --> db
  serve -- "start job / session" --> cu0
  serve -- "LAN or relay" --> cu
  cu0 --> rt
  cu --> rtw
  rt -- "tools" --> gw
  rt -- "HTTP(S)" --> proxy
  rtw -- "tools (forwarded)" --> gw
  gw -- "member token" --> ks
  serve -- "member token" --> org
  cu -- "machine token" --> relay
  idx --> ks
```

| Container | Responsibility | Holds secrets? | Talks to |
|---|---|---|---|
| `dat serve` | Run state machine, scheduling, connectors, intent execution, suspend/resume, cleanup; serves `api` to the app (local socket) and phone (relay) | Tracker, VC, knowledge member token, model subscriptions | DB, compute daemons, gateway, tracker, VC, team server |
| `dat-app` / mobile | Show state, collect decisions (inbox answers, reviews, starts) | No. Never opens `state.db`; every read, decision and credentialed read (ticket lists) goes through `api` | `dat serve` `api`: local socket (desktop, across into WSL2 on Windows) or relay (phone) |
| `state.db` | Source of truth for one member: runs, events, inbox, usage | Not tokens (those are in the secret store) | — |
| MCP gateway | Expose MCP tools to jobs per grant; audit calls | External MCP and knowledge credentials | Runtimes, MCP servers, knowledge server (MCP), `api` debug tools |
| Egress proxy | Allowlist per job key; read-only mirror of the private registries a repo declares. Not built yet: injects the model credential and refuses foreign keys; every registry through the mirror, cached | Private registry tokens (per job). Target: model subscriptions too (in memory, per job) | Runtimes, model API, registries |
| Runtime | Where one job works | Target: none (the proxy injects the model credential). Today: the model credential (ADR 0012); boxes get dev-only box secrets | Gateway, proxy |
| Compute daemon | Own tmux sessions on one machine; start runtimes; report results | Machine token | Orchestrator (LAN/relay) |
| Team server | Org, relay, knowledge, catalogue, indexer | Its own keys; read-only indexing credential (ADR 0014) | Members' orchestrators, machines, VC host (read-only: indexing, access checks) |

Only `dat serve` executes side effects on outside systems. Everything else either reads, or asks
`dat serve` through an intent or a command.

## Crate layout (target)

```
crates/
  core/          types only: run, state, track, event, intent, check, suspension, package manifest
  workflow/      state machine: transitions, checks, suspend/resume, routes  (no I/O)
  store/         SQLite schema, migrations, event append, queries
  connectors/    tracker/ (jira, local, github-issues) · vc/ (hosted: github, gitlab, bitbucket; local)
                 · accounts (connections, auth resolution, whoami/scope tests)
  runtime/       runtime kinds: repo, box, crawl; egress allowlists; gates
  compute/       compute daemon + client: sessions, placement, transport (LAN, relay)
  gateway/       MCP gateway
  proxy/         egress proxy
  knowledge/     knowledge client (asset manifest, MCP tool contract) + server
  chat/          chat sessions, model adapters, run hand-off
  team/          org service, relay (server side)
  api/           host-side API the UIs call (shared by desktop and remote/phone)
  dat/           the binary: CLI + `serve`, wiring only
app/             Tauri shell + React UI (desktop, mobile)
packages/        built-in workflow packages (team, light, design-first)
```

Port from `main` per crate (see [roadmap](../roadmap.md)); don't copy whole files that mix parts.

## Dependency rules (fitness functions)
Enforced by the check command (`cargo metadata` test + `cargo deny`), so a violation fails CI and
the agent's loop.

1. `core` depends on no other workspace crate and on no I/O crate (`tokio`, `reqwest`, `rusqlite`).
2. `workflow` depends only on `core`. It decides transitions; it never calls a connector, the
   store or a runtime directly. Effects go through traits (`Effects`) that `dat` wires.
3. `connectors`, `runtime`, `compute`, `knowledge`, `chat` depend only on `core`: never on `store`
   and never on each other. They return values; only `dat` records events and writes state.
   Shared needs go to `core` or are wired in `dat`.
4. `api` runs inside `dat serve` and is the only way the desktop app (local socket) and the phone
   (relay) reach dat. It depends on `store` and `core`: it reads, inserts only `requests` rows,
   and holds no credential itself; credentialed reads (ticket lists) go through a trait `dat`
   implements with the connectors. No credentialed writes outside serve's effect executor.
   `api` also serves chat's read-only dat debug tools as an MCP server to the gateway (chat.md).
5. `gateway` and `proxy` are separate processes depending only on `core`; they keep their own
   audit log, which serve ingests as events.
6. `team` (server side) depends only on `core`; it never links member-side crates (`store`,
   `workflow`, `connectors`).
7. `dat` is the only crate that depends on everything; it contains wiring and CLI parsing, no logic.
8. No dependency cycles (Cargo enforces between crates).
9. One HTTP client and one async runtime in the tree (`cargo deny` bans duplicates).
10. Frontend: screens never import other screens; shared code lives in `app/src/shared`
    (dependency-cruiser).

Revisit rule 3 if wiring in `dat` grows past one screen per pair of parts; that means a missing
concept in `core`.
