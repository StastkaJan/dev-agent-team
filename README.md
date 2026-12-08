# dev-agent-team (`dat`)

**Your own team of AI developers, run from your desktop.** Hand it a Jira ticket or a PR you were
asked to review. Agents plan, write code, run the tests and review each other's work in sandboxed
containers. You get a pull request or a drafted review back. You step in at a few fixed points
and nowhere else.

```mermaid
flowchart LR
    T[Ticket<br/>Jira / @claude comment] --> O
    R[Review request<br/>GitHub · GitLab · Bitbucket] --> O
    C[Chat] --> O
    O[dat serve<br/>orchestrator] --> A[Agents in sandboxes<br/>plan · code · test · review]
    A --> O
    O -->|needs you| I[Inbox<br/>approve plan · review diff · answer]
    I --> O
    O --> P[PR / review comments<br/>+ ticket write-back]
```

## Why it is built this way

- **Code drives, agents think.** A deterministic state machine moves each run. Agents return
  *intents* (a plan, a diff, review findings); only the orchestrator pushes, comments or calls
  outside systems.
- **Cheap checks before expensive ones.** Builds, linters and tests from your profile gate the work
  before any AI reviewer looks at it.
- **No secrets in the sandbox.** Agents never hold tracker, VC or MCP credentials. A proxy injects
  the model credential, the network is allowlisted and agents reach MCP tools only through a gateway.
- **You stay the author.** Plans, local diffs and drafted PR reviews wait in your inbox. Nothing is
  posted under your name until you approve it.
- **Everything is bounded and recorded.** Turns, rounds and cost have limits. Every step is an event,
  and usage is tracked per subscription.

## What you get

| | |
|---|---|
| **My tickets** | Your backlog. *Send to dev team* (or comment `@claude` on the ticket) starts a run. |
| **Reviews** | PRs waiting for your review. The team drafts inline comments; you edit and submit. |
| **Inbox** | Everything that needs you: questions, plan approval, escalations, ready PRs. |
| **Chat** | Ask about code, start runs, or debug why a run got stuck. |
| **Workflow packages** | Roles, prompts and bounds per workflow (`packages/team`, `packages/opus-light`). Write your own. |
| **Workers** | Offload jobs to other machines on your LAN or paired over a relay. |
| **Phone** | The same inbox and runs, remotely. |
| **Subscriptions** | Several Claude (or Codex) subscriptions, rotated when one runs out of quota. |

## Quick start

Linux x86_64 and Docker. Grab the `.AppImage`, `.deb` or `.rpm` from the GitHub releases, then run
`dat doctor`: every `FIX` line names the command that fixes it.

From source (Rust stable, Node 24, pnpm 11, [Tauri v2 prerequisites](https://v2.tauri.app/start/prerequisites/)):

```sh
docker build -t dat/agent-base images/agent-base
docker build -t dat/agent-playwright images/agent-playwright
docker build -f images/proxy/Dockerfile -t dat/proxy .
cargo build --release
(cd app && pnpm install && pnpm tauri build --no-bundle)
cp .env.example .env && chmod 600 .env

target/release/dat doctor   # what's missing, and how to fix it
target/release/dat serve    # the orchestrator; keep it running
target/release/dat-app      # the desktop app
```

Then connect your accounts (Claude, Jira, GitHub/GitLab/Bitbucket) in **Settings**, pick a profile
and send your first ticket. Full walkthrough: [docs/MANUAL.md](docs/MANUAL.md).

## Repository map

| Path | What lives there |
|---|---|
| `crates/dat` | The `dat` CLI and `dat serve`: orchestrator, connectors, runner, wiring |
| `crates/core` | Shared domain types, no I/O |
| `crates/api` | The API the app and phone call |
| `crates/proxy`, `crates/mcp-gateway` | Model-credential proxy and MCP gateway for sandboxes |
| `crates/remote`, `crates/relay`, `crates/org` | Workers, remote access, team tokens |
| `crates/knowledge` | Knowledge connector |
| `app/` | Desktop and mobile UI (Tauri + React) |
| `packages/` | Workflow packages: prompts, schemas and role skills |
| `profiles/`, `config/` | Repositories, gates and per-member settings |
| `images/` | Agent and proxy container images |
| `docs/` | Design, specs, ADRs, manual |

## Status

Used daily on real tickets, and mid-refactor. This `refactor` branch is `main`'s code plus the
target design in `docs/`. The code moves toward that design in steps with pass/fail exit checks
([roadmap](docs/roadmap.md), [ADR 0025](docs/adr/0025-refactor-main-in-place.md),
[ADR 0033](docs/adr/0033-build-on-refactor-branch.md)).

## Read next

- [docs/VISION.md](docs/VISION.md): the target picture on one page
- [docs/MANUAL.md](docs/MANUAL.md): install, accounts, profiles, daily use, workers
- [docs/HOW_IT_WORKS.md](docs/HOW_IT_WORKS.md): what happens under the hood
- [docs/README.md](docs/README.md): architecture, part specs, ADRs
- [AGENTS.md](AGENTS.md): rules for coding agents working on this repo

## License

Free for personal and other noncommercial use under the [PolyForm Noncommercial License 1.0.0](LICENSE). Commercial use needs a separate license from the author.
