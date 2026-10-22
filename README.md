# dev-agent-team

A code-driven dev team of Claude agents that runs on your laptop.

- **Ticket → PR:** a Jira ticket assigned to you goes through triage, planning,
  tests-first implementation, review and CI until the only thing left is your
  review of the PR.
- **PR reviews:** a PR someone else asked you to review goes through repeated
  independent review rounds and per-finding verification. You get drafted inline
  comments to edit and submit. Nothing is posted until you submit.

The orchestrator is a deterministic state machine in Rust. Agents are stateless
Claude Code CLI runs, one Docker container per call, JSON in and JSON out. A
Tauri desktop app shows the inbox, issues, reviews and workflows.

Status: phase 1 plus the review track. See [docs/PROGRESS.md](docs/PROGRESS.md).

## How it works

```
Jira / Bitbucket ◄── poll ── dat serve (state machine, SQLite) ── docker run per agent call
                                   │                                  └─ egress proxy allowlist
                                   └── state.db ◄── dat-app (tray, inbox, review UI)
```

- **Code drives, agents think.** Transitions, gates (tests, lint, build), git,
  PRs and comments are code. Agents return structured output against a JSON
  schema per role.
- **Access control is Docker config.** Each role has its own mounts (read-only,
  read-write, read-only overlays such as `tests/` for the implementer) and an
  egress allowlist enforced by a proxy. Agents never hold VCS or Jira
  credentials.
- **Bounded everything.** Debate rounds, fix rounds and review rounds are capped.
  Hitting a cap escalates to your inbox.
- **Quota-aware.** A pool of Claude subscriptions with 5-hour/7-day usage
  tracking, auto-switch on exhaustion, and resume when quota returns.

Both lifecycles are described in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)
(§3 and §3.5) and drawn in the app's **Workflows** tab.

## Requirements

- Linux (macOS should work but is untested), Docker
- Rust (stable), Node 24 (for the app)
- Tauri v2 system packages for the app (webkit2gtk etc., see the Tauri docs)
- A Claude subscription (or API key)
- Bitbucket: the [`bkt`](https://github.com/avivsinai/bitbucket-cli) CLI logged in, or a token in `.env`
- Jira: [`acli`](https://developer.atlassian.com/cloud/acli/) logged in (`acli jira auth login --web`), or an API token in `.env`
  (without either the ticket track pauses; reviews still run)

## Setup

```sh
# 1. Images
docker build -t dat/agent-base images/agent-base
docker build -f images/proxy/Dockerfile -t dat/proxy .

# 2. Secrets: one gitignored .env (see .env.example)
cp .env.example .env && chmod 600 .env
#    Claude login: log in in the browser, the token lands in .env as
#    CLAUDE_TOKEN_SUB_A (no copy-paste)
scripts/credentials-add.sh sub-a
scripts/credentials-test.sh sub-a
#    Jira: `acli jira auth login --web` is enough, or fill JIRA_EMAIL / JIRA_TOKEN.
#    Bitbucket: `bkt auth login` is enough, or fill BITBUCKET_EMAIL / BITBUCKET_TOKEN.

# 4. Profile: copy profiles/default to profiles/<you>/, set tracker, repos
echo <you> > config/active_profile

# 5. Build
cargo build --release
cd app && npm install && npx tauri build --no-bundle && cd ..
```

## Usage

```sh
target/release/dat serve              # the orchestrator loop (keep it running)
target/release/dat-app                # desktop app (tray; closing the window hides it)

dat tickets                           # my tickets (profile backlog_jql)
dat start PL-123                      # hand a ticket to the team (or comment the trigger keyword)
dat review-requests                   # open PRs where I'm a reviewer
dat review video-player 1266          # hand a PR to the team for review
dat status | dat inbox | dat answer <id> <text>
dat creds [--refresh]                 # credential pool and usage
```

After rebuilding the app, quit it from the tray and start it again.

## Workflow packages

Select a **Workflow package** in My tickets or Reviews before starting a run.
The Workflows tab lists installed packages and shows each package's runs.

- **Dev team** (`team`): the original workflows and model choices, still the
  default for existing runs, CLI commands, trigger comments, and auto reviews.
- **Opus light** (`opus-light`): Opus 5.5 handles ticket triage, then one lead
  implements, tests, self-reviews, and prepares PR text. The host runs checks and
  publishes through the existing integrations. PR reviews use one lead pass and
  the existing editable drafts and submit action. Optional read-only subagents
  use the same model; they are disabled unless selected for the run.

```sh
dat packages                                    # installed packages, JSON
dat start PL-123 --package opus-light
dat review video-player 1266 --package opus-light --subagents
```

A run records its package ID, version, and helper choice in its existing context;
active runs cannot switch packages. No database migration is needed. A changed
package version pauses its old runs with a clear error instead of switching their
workflow. Keep a package version's files unchanged while runs use it; install a
new variant under a new ID to run both side by side.

Local bundles live in `packages/<id>/`: `package.json` declares identity, version,
engine, supported capabilities (`ticket`, `review`), model, and helper support.
Single-agent bundles provide `triage.md`/`work.md` for tickets and `review.md` for
reviews, with optional `_common.md`. Copy `opus-light` and change the ID/model/
prompts to add a variant without changing app code. Manifests are validated before
starting; unknown capabilities and engines are rejected. The shared output
schemas remain in `schemas/`.

This first package API supports the built-in `team` and `single_agent` engines.
New kinds of functionality need a host engine/capability and app support; packages
do not load arbitrary executable code or UI. Credentials, isolation, gates,
publishing, and inbox handling stay in the host.

The lightweight engine uses stateless calls with persisted task context and prior
results, not a persistent Claude chat session. Implementation/fix calls are capped
at four until you give direction or retry; quota waits do not consume attempts.
Helpers have only Read/Grep/Glob, no further delegation, and 30 turns each. The
prompt requests at most two at once (an advisory limit); all helpers share the
parent job's container timeout. `dat serve --max-jobs` limits host jobs, not helpers.

Build both CLI and app after upgrading, then restart the app and orchestrator when
current jobs finish. The new CLI is required by the package picker.

Create your own bundle with `dat package-new my-workflow --model MODEL`, then run
`dat package-check`. See [Package authoring](docs/PACKAGE_AUTHORING.md) for prompt
contracts, Git hosting, installation, and the automatic draft-PR workflow. The
repository's [dat-package skill](.agents/skills/dat-package/SKILL.md) handles this
workflow in Codex and Claude Code.

## Configuration

| Where | What |
|---|---|
| `packages/<id>/` | Workflow package manifest and single-agent prompts |
| `config/agents.yaml` | Roles: model, tools, workspace mounts, egress, limits |
| `prompts/<role>.md`, `schemas/<role>.json` | Role instructions and output schema |
| `profiles/<name>/profile.yaml` | Tracker, branch naming, PR rules, review rounds (`review:`) |
| `profiles/<name>/repos.yaml` | Repos: VCS, checkout, base branch, layout, commands, UAT |
| `.env` | All secrets: `CLAUDE_TOKEN_<ID>` per subscription, Jira, Bitbucket ([.env.example](.env.example)) |
| `config/credentials.yaml` | Optional: credential pool settings (default: every `CLAUDE_TOKEN_<ID>` in `.env`) |

Profiles deep-merge over `profiles/default`, so a profile only lists what differs.

## Testing

```sh
cargo test                                         # unit tests
cd app && npx tsc --noEmit                         # app types
```

End-to-end runs use the `e2e` profile: a sandbox repo with a local tracker
and local VCS, all roles on Haiku. The steps are in
[.claude/skills/dat-sandbox-e2e](.claude/skills/dat-sandbox-e2e/SKILL.md).

## Repository layout

```
crates/core      shared types, CLI stream parser (quota signals)
crates/dat       orchestrator: flow.rs (ticket track), review.rs (review track),
                 runner (containers), pool (credentials), vcs, tracker, gates
crates/proxy     egress proxy
app/             Tauri v2 desktop app (React)
config/ prompts/ schemas/ profiles/ images/ scripts/ docs/
data/ .env       gitignored: state.db, worktrees, job transcripts; secrets
```

## Caveats

- Running subscriptions headlessly and rotating several of them may conflict
  with Anthropic's consumer terms. Check the current terms first. An API key is
  the compliant fallback (ARCHITECTURE.md §15).
- An agent container gets exactly one secret, its Claude token, passed by
  variable name (not visible in `ps`). VCS and Jira credentials never leave the host.

## License

[MIT](LICENSE)
