# 04. Deployment and network boundaries

## Where things run

| Machine | Runs | Notes |
|---|---|---|
| Member's machine | `dat serve`, `dat-app`, gateway, proxy, local compute daemon, Docker | Orchestrator and compute daemon need **Linux, macOS or WSL2** (decided, ADR 0007); only `dat-app` runs natively on Windows, talking to `dat serve`'s `api` over a local socket that crosses into WSL2; it never opens `state.db` (SQLite locking across the WSL boundary is unreliable); the orchestrator works without the team server (offline mode: no relay, no shared knowledge). |
| Personal worker | Compute daemon, Docker (Linux, macOS or WSL2) | Paired to one member. LAN or relay. |
| Shared team machine | Compute daemon, Docker | Paired to the org; admits members by scope; per-member usage. |
| Team server | org, relay, knowledge server, indexer | One host to start (systemd units, like `main`'s org-relay deploy). Split only for a named reason (e.g. indexer load). |
| Phone | Mobile app | Reaches the member's orchestrator through the relay only. |

## Boundaries
Every arrow that crosses a process or network. "Retry owner" is the only layer that retries.

| From → to | Protocol | Timeout / deadline | Retry owner | Idempotency | When the far side is down |
|---|---|---|---|---|---|
| Orchestrator → tracker | HTTPS API or vendor CLI | per call **(confirm)** 30 s | Effect executor (reads: poll loop) | Effect `idem_key`; comment marker checked before writing | Run continues; write-back stays a pending effect row; connection status red |
| Orchestrator → VC host | HTTPS API / git over HTTPS | API 30 s, push per repo size **(confirm)** | Effect executor (reads: orchestrator step) | Effect `idem_key`; PR found by branch before create; comments carry a marker | Effect retried to its bound → escalation; CI wait just keeps polling |
| Orchestrator → compute daemon | Unix socket (local), Noise over LAN or relay | connect 10 s; job deadline = role timeout | Orchestrator (op is resumable by id) | Op id; daemon keeps result until ack | Run suspends `host`; probe with backoff + jitter |
| Compute daemon → relay | Noise over TCP | keepalive **(confirm)** 30 s | Daemon reconnect loop with backoff | Session ids survive reconnect | Sessions keep running; results wait for ack |
| Runtime → model API | HTTPS via egress proxy | Agent CLI's own; job wall clock bounds it | Agent CLI (not us) | n/a | Job fails; quota classifier decides `quota` suspension vs error |
| Runtime → gateway | MCP (stdio/HTTP) | per tool call **(confirm)** 60 s | Agent | Read tools are safe; write tools need an intent instead | Tool error returned to the agent |
| Gateway → knowledge server | HTTPS | 10 s | Gateway, 1 retry with jitter for reads only | Reads only from runtimes | Tool returns "knowledge unavailable"; job continues |
| Runtime → internet | HTTP(S) via proxy | — | — | — | Allowlist miss → refused + evented |
| App → orchestrator | `api` over a local socket (into WSL2 on Windows); `api` inserts a `requests` row; credentialed reads also via `api` | UI shows pending after 2 s | UI (user retries) | One open answer per inbox item | Request waits until serve runs; app shows it pending, keeps drafts |
| Phone → orchestrator | Relay | 10 s | Phone | Same commands as desktop | "Away" state after grace period |
| Orchestrator → team server (org) | HTTPS | 10 s | Orchestrator, backoff | Token refresh is idempotent | Cached grants used until expiry; then shared machines unavailable |

## Updates
Binaries are signed; orchestrator and daemons update by drain → swap → restart. A daemon drains
by finishing or handing back sessions before restart. Version compatibility is negotiated at pairing
and on every connect (ADR 0017) (ported from `main`'s `update/`).

## Cost (to estimate once usage numbers exist)
- Model spend: per member subscriptions; visible in Usage.
- Team server: one small VM to start; knowledge index storage grows with repos × revisions.
- Shared machines: owned hardware or cloud boxes; per-member usage recorded for fairness.
