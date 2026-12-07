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
| Orchestrator → tracker | HTTPS API or vendor CLI | per call 30 s | Effect executor (reads: poll loop) | Effect `idem_key`; comment marker checked before writing | Run continues; write-back stays a pending effect row; connection status red |
| Orchestrator → VC host | HTTPS API / git over HTTPS | API 30 s, push 5 min + 1 min per 100 MiB of pack | Effect executor (reads: orchestrator step) | Effect `idem_key`; PR found by branch before create; comments carry a marker | Effect retried to its bound → escalation; CI wait just keeps polling |
| Orchestrator → compute daemon | Unix socket (local), Noise over LAN or relay | connect 10 s; job deadline = role timeout | Orchestrator (op is resumable by id) | Op id; daemon keeps result until ack | Run suspends `host`; probe with backoff + jitter |
| Compute daemon → relay | Noise over TCP | keepalive 30 s | Daemon reconnect loop with backoff | Session ids survive reconnect | Sessions keep running; results wait for ack |
| Runtime → model API | HTTPS via egress proxy | Agent CLI's own; job wall clock bounds it | Agent CLI (not us) | n/a | Job fails; quota classifier decides `quota` suspension vs error |
| Runtime → gateway | MCP (stdio/HTTP) | per tool call 60 s (above the gateway's 50 s upstream default) | Agent | Read tools are safe; write tools need an intent instead | Tool error returned to the agent |
| Gateway → knowledge server | HTTPS | 10 s | Gateway, 1 retry with jitter for reads only | Reads only from runtimes | Tool returns "knowledge unavailable"; job continues |
| Runtime → internet | HTTP(S) via proxy | — | — | — | Allowlist miss → refused + evented |
| App → orchestrator | `api` over a local socket (into WSL2 on Windows); `api` inserts a `requests` row; credentialed reads also via `api` | UI shows pending after 2 s | UI (user retries) | One open answer per inbox item | Request waits until serve runs; app shows it pending, keeps drafts |
| Phone → orchestrator | Relay | 10 s | Phone | Same commands as desktop | "Away" state after grace period |
| Orchestrator → team server (org) | HTTPS | 10 s | Orchestrator, backoff | Token refresh is idempotent | Cached grants used until expiry; then shared machines unavailable |

## Updates and releases
Binaries are signed; orchestrator and daemons update by drain → swap → restart. A daemon drains
by finishing or handing back sessions before restart. Version compatibility is negotiated at pairing
and on every connect (ADR 0017) (ported from `main`'s `update/`). Machine self-update rules:
[compute-units.md](../parts/compute-units.md#self-update).

Releases (kept from `main`, decided 2026-11-10):
- A release is a Linux tarball plus a manifest (version, assets with size and SHA-256, protocol
  version, `rollback_to_previous`, minimum updater), signed with **minisign**; machines verify the
  signature against the pinned key (`release/minisign.pub`) before installing.
  `release/policy.json` is the per-release policy the manifest is built from (`min_updater`,
  `not_auto`, `no_rollback`), validated in CI with the updater's own parser.
- Catalogue assets use SSH-signed git tags instead ([ADR 0016](../adr/0016-signing-and-revocation.md));
  the two keys and tools stay separate.
- CI builds and publishes releases (`release.yml`) and package bundles (`packages.yml`).
- Services run a copy in `bin/` (installed by temp name + rename), never `target/release/`: a
  rebuild rewrites that file in place and the running service dies (SIGBUS on `main`). Updates
  swap the copy the same way, so a running process keeps its old file.
- Desktop: `install-desktop.sh` (Linux) and the Tauri bundles; Android: `android-build.sh`
  (debug-signed by default; release signed with the member's keystore, or by CI).
- Port: `release/`, `scripts/release-manifest.sh`, `scripts/release-key-check.sh`,
  `.github/workflows/`, `crates/dat/src/update/`.

## Cost (to estimate once usage numbers exist)
- Model spend: per member subscriptions; visible in Usage.
- Team server: one small VM to start; knowledge index storage grows with repos × revisions.
- Shared machines: owned hardware or cloud boxes; per-member usage recorded for fairness.
