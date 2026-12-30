# dev-agent-team (`dat`)

**dat turns review requests and tickets into work you only have to approve.**

Coding agents are fast, but you end up babysitting them: watching a terminal, re-running the tests,
re-reading a diff nobody checked. dat runs the whole loop on your own machine and brings you in to
decide.

- **PR reviews.** Several reviewers read the change independently, and a fresh agent tries to
  disprove each finding. You get draft comments to edit and send.
- **Tickets to pull requests (beta).** Plan, tests first, code, your project's own checks, review.
  You approve the diff before anything is pushed. Small, clear tickets work best; many others still
  stop and ask for help.

**For** developers on Linux who review a lot of pull requests, or want to hand off small tickets and
keep the last word. **Not for you if** you are on macOS or Windows, or want a hosted service.

```mermaid
flowchart LR
    R[Review request<br/>GitHub · GitLab · Bitbucket] --> O
    T[Ticket<br/>Jira / @claude comment] --> O
    C[Chat] --> O
    O[dat serve<br/>orchestrator] --> A[Agents in sandboxes<br/>plan · code · test · review]
    A --> O
    O -->|needs you| I[Inbox<br/>edit review · approve plan · answer]
    I --> O
    O --> P[Review comments / PR<br/>+ ticket write-back]
```

## Why not just run an agent yourself?

- **Your checks decide, not the agent's word.** Your linters, builds and tests run before any AI
  reviewer looks at the change.
- **Nobody marks their own homework.** In the `team` package one agent writes the tests, another the
  code, and others review it.
- **It works while you don't watch.** Runs wait in an inbox until they need you.

## What it costs

You pay your model provider; dat itself adds nothing. On our own repositories a review lately costs
about $7 (median, API list prices), and a large ticket has cost $69. The app shows the cost of every
run, but **dat has no cost limit yet: set a monthly limit at your provider.** Smaller models are
cheaper; a workflow package sets the model of each role.

## Why it is built this way

- **Code drives, agents think.** A deterministic state machine moves each run. Agents return
  *intents* (a plan, a diff, review findings); only the orchestrator pushes, comments or calls
  outside systems.
- **No tracker or Git logins in the sandbox.** Agents never hold tracker, VC or MCP credentials. The
  network is allowlisted and agents reach MCP tools only through a gateway. The one login a job's
  container does hold is the model's ([isolation and secrets](docs/HOW_IT_WORKS.md#isolation-and-secrets)).
- **You stay the author.** Local diffs and drafted PR reviews wait in your inbox: by default no code
  is pushed and no review is posted until you approve it. After you approve the diff, dat writes the
  PR's title and text, marks it ready and can comment on the ticket without asking again.
- **Everything is bounded and recorded.** Turns and rounds have limits. Cost has none yet: it is
  recorded per run and shown in the app. Every step is an event, and usage is tracked per
  subscription.

## What you get

| | |
|---|---|
| **Reviews** | PRs waiting for your review. The team drafts inline comments; you edit and submit. |
| **My tickets** (beta) | Your backlog. *Send to dev team* (or comment `@claude` on the ticket) starts a run. |
| **Inbox** | Everything that needs you: questions, plan approval, escalations, ready PRs. |
| **Chat** | Ask about code, start runs, or debug why a run got stuck. |
| **Workflow packages** | Roles, prompts and bounds per workflow (`packages/team`, `packages/opus-light`). Write your own. |
| **Workers** | Offload jobs to other machines on your LAN or paired over a relay. |
| **Phone** | The same inbox and runs, remotely. |
| **Models** | Claude or Codex, with an API key (recommended) or your own plan's login. |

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

Then, in the app's **Settings**: add an Anthropic API key under **Subscriptions**, connect GitHub,
GitLab or Bitbucket, and add a repository. Open **Reviews** and send your first PR to the team. Jira is
needed only for tickets. Full walkthrough: [docs/MANUAL.md](docs/MANUAL.md).

## Repository map

| Path | What lives there |
|---|---|
| `crates/dat` | The `dat` CLI and `dat serve`: orchestrator, connectors, runner, wiring |
| `crates/core` | Shared domain types, no I/O |
| `crates/api` | The API the app and phone call |
| `crates/proxy`, `crates/mcp-gateway` | Network allowlist proxy and MCP gateway for sandboxes |
| `crates/remote`, `crates/relay`, `crates/org` | Workers, remote access, team tokens |
| `crates/knowledge` | Knowledge connector |
| `app/` | Desktop and mobile UI (Tauri + React) |
| `packages/` | Workflow packages: prompts, schemas and role skills |
| `profiles/`, `config/` | Repositories, gates and per-member settings |
| `images/` | Agent and proxy container images |
| `docs/` | Design, specs, ADRs, manual |

## Status

Alpha, and mid-refactor. `docs/` also describes a target design that isn't all built; the code moves
toward it in steps with pass/fail exit checks ([roadmap](docs/roadmap.md),
[ADR 0025](docs/adr/0025-refactor-main-in-place.md)).

## Read next

- [docs/VISION.md](docs/VISION.md): the target picture on one page
- [docs/MANUAL.md](docs/MANUAL.md): install, accounts, profiles, daily use, workers
- [docs/HOW_IT_WORKS.md](docs/HOW_IT_WORKS.md): what happens under the hood
- [docs/README.md](docs/README.md): architecture, part specs, ADRs
- [AGENTS.md](AGENTS.md): rules for coding agents working on this repo

## License

Free for personal and other noncommercial use under the [PolyForm Noncommercial License 1.0.0](LICENSE). Commercial use needs a separate license from the author.
