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

**Docs:** [User manual](docs/MANUAL.md) (install, connect accounts, daily use) ·
[Features](docs/features/README.md) (list + flow charts) · [How it works](docs/HOW_IT_WORKS.md) (overview) · [Architecture](docs/ARCHITECTURE.md)
(full design) · [Code reference](docs/reference/README.md) (every subsystem, file:line, diagrams) ·
[Package authoring](docs/PACKAGE_AUTHORING.md)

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

- Linux (macOS should work but is untested), Docker 28 or newer (dat's internal networks use isolated gateways)
- Rust (stable), Node 24 and pnpm 11 for the app. Dependency build scripts are blocked
  unless approved in `app/pnpm-workspace.yaml` (`allowBuilds`, only esbuild today);
  an unapproved one fails `pnpm install` with `ERR_PNPM_IGNORED_BUILDS`.
- Tauri v2 system packages for the app (without them the build fails with
  `webkit2gtk-4.1 ... was not found`):
  ```sh
  # Fedora
  sudo dnf install webkit2gtk4.1-devel openssl-devel curl wget file \
    libappindicator-gtk3-devel librsvg2-devel libxdo-devel
  sudo dnf group install c-development
  # Debian / Ubuntu
  sudo apt install libwebkit2gtk-4.1-dev build-essential curl wget file \
    libxdo-dev libssl-dev libayatana-appindicator3-dev librsvg2-dev
  ```
  Other distros: see the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/).
- A Claude subscription (or API key)
- Bitbucket: the [`bkt`](https://github.com/avivsinai/bitbucket-cli) CLI logged in, or a token in `.env`
- GitHub / GitLab: `gh` / `glab` logged in, or a token in `.env`
- Jira: [`acli`](https://developer.atlassian.com/cloud/acli/) logged in (`acli jira auth login --web`), or an API token in `.env`
  (without either the ticket track pauses; reviews still run)

## Setup

```sh
# 1. Images
docker build -t dat/agent-base images/agent-base
docker build -t dat/agent-playwright images/agent-playwright
docker build -f images/proxy/Dockerfile -t dat/proxy .

# 2. Secrets: one gitignored .env (see .env.example)
cp .env.example .env && chmod 600 .env
#    Claude login: log in in the browser, the token lands in .env as
#    CLAUDE_TOKEN_SUB_A (no copy-paste)
scripts/credentials-add.sh sub-a
scripts/credentials-test.sh sub-a
#    Jira: `acli jira auth login --web` is enough, or fill JIRA_EMAIL / JIRA_TOKEN.
#    Bitbucket: `bkt auth login` is enough, or fill BITBUCKET_EMAIL / BITBUCKET_TOKEN.
#    GitHub / GitLab: `gh auth login` / `glab auth login`, or GITHUB_TOKEN / GITLAB_TOKEN.

# 4. Profile: pick a team profile in the app (Settings → Workspace), or
echo <profile> > config/active_profile   # per machine, not in Git
#    Your Settings edits go to config/local/<profile>/ (not in Git), on top of
#    the shared profiles/<profile>/.
#    Repo checkouts: `source` / `vcs_defaults.source_dir` point at existing local
#    clones and are optional. A path missing on this machine falls back to a clone
#    the app manages in data/repos (HTTPS with the provider token from .env, else SSH
#    keys). Relative `source` paths are relative to this folder.

# 5. Build
cargo build --release
cd app && pnpm install && pnpm tauri build --no-bundle && cd ..

# 6. Check: every FIX line says what is missing and how to fix it
target/release/dat doctor
```

## Usage

```sh
target/release/dat serve              # the orchestrator loop (keep it running)
target/release/dat-app                # desktop app (tray; closing the window hides it)

dat tickets                           # my tickets (profile backlog_jql)
dat stop PL-123                       # cancel a running ticket or review (requires dat serve)
dat start PL-123                      # hand a ticket to the team (or comment the trigger keyword)
dat review-requests                   # open PRs where I'm a reviewer
dat review video-player 1266          # hand a PR to the team for review
dat status | dat inbox | dat answer <id> <text>
dat creds [--refresh]                 # credential pool and usage
```

After rebuilding the app, quit it from the tray and start it again.
`scripts/update.sh` does the whole update: pull, rebuild, restart (see the manual).

Prebuilt Linux x86_64 releases: each `v*` tag publishes a `.deb`, an `.rpm` and a
tarball on the GitHub release page (built on Ubuntu 22.04; tested on Ubuntu 22.04,
24.04 and current Fedora). Tags with a suffix (`v0.2.0-alpha.1`) are pre-releases.

- **deb / rpm** (recommended): `sudo apt install ./dev-agent-team-<tag>-amd64.deb` or
  `sudo dnf install ./dev-agent-team-<tag>-x86_64.rpm`. Installs `dat-app` with an
  app menu entry, `dat`, and a systemd user service; enable it with
  `systemctl --user enable --now dat-serve`. Your folder is `~/.local/share/dev-agent-team`
  (`.env`, `data/`, `config/local/`); the package refreshes its shipped files there
  (profiles, prompts, schemas, ...) on each start, so edit those through Settings.
  Build the images once from that folder: `dat doctor` prints the exact commands.
- **tarball**: unpack every version into the **same** folder, e.g.
  `tar -xzf dev-agent-team-<tag>-linux-x86_64.tar.gz -C ~/.local/share`
  (`.env`, `data/` and `config/local/` live there and are not in the tarball), then
  follow Setup from step 1, skipping step 5. You need the webkit2gtk-4.1 runtime.

Linux, source checkout or tarball: `scripts/install-desktop.sh` adds an app menu entry for `dat-app` and runs
`dat serve` as a systemd user service (`journalctl --user -u dat-serve -f` for logs,
`--uninstall` to remove both).

## App packages by role

Ticket tracking is the shared core: every profile can browse, filter, and open
its tickets, including descriptions and comments. Optional host app packages
control the rest of the workspace:

| App package | Adds |
|---|---|
| `coding` | Send tickets to the dev team, implementation runs, ticket-to-PR workflows |
| `reviews` | PR review requests, review runs, findings, PR review workflows |

Usage, Subscriptions, and Settings are always available in every workspace.
Enabled automation packages also share the inbox.
Set `app_packages` in `profiles/<name>/profile.yaml`:

```yaml
app_packages: []                  # Account manager / ticket tracking only
# app_packages: [coding]          # Implementation only
# app_packages: [reviews]         # Reviewer only
# app_packages: [coding, reviews] # Developer (default when omitted)
```

`profiles/account-manager` provides the ticket-only starting point. Configure its
tracker URL and query for your organization, then select it using `DAT_PROFILE`
or `config/active_profile`. No repository setup, Docker, or Claude credential is
needed for ticket tracking. The desktop app still needs the built `dat` CLI and
tracker authentication. `dat serve` stays idle without loading agents or
credentials when no automation packages are enabled.

Use Settings → Packages to change packages. The runner reloads configuration
after current steps finish. Disabled workflows are hidden, manual starts are rejected, automatic
triggers are skipped, and existing runs stay stored without advancing. Desktop
notifications follow the enabled packages. These are workspace features, not
multi-user access controls; the local database is still shared.

`dat app-packages` prints the active features. `dat packages` lists workflow
bundles with only their enabled capabilities. App packages are built-in host
modules; the workflow bundles below configure the engines within them. New
business workflows need a host module and UI, rather than a coding prompt with a
different role name.

## Settings

The **Settings** tab is available in every workspace:

- **Workspace:** setup check (`dat doctor`), switch existing profiles, and configure
  the Jira URL, ticket queries, and trigger keyword. Profile switching is blocked
  while unfinished runs exist. Changes are saved as personal overrides in
  `config/local/<profile>/`; **Reset to team profile** drops them.
- **Packages:** enable Coding and PR reviews independently, configure automatic
  reviews, and install workflow packages from an HTTPS Git URL. Select an optional
  branch/tag and package subdirectory for repositories containing multiple bundles.
  The installer records the exact commit and copies only the validated manifest and
  prompts; it never runs install scripts, hooks, or downloaded application code.
  Existing IDs cannot be overwritten, and packages used by active runs cannot be removed.
- **Secrets:** the GitHub, GitLab, Bitbucket, and Jira credentials your tracker and
  repositories use, edited inline. Unset rows show the CLI login used instead.
  **Test connections** calls each service. Values travel to the CLI over stdin, stay in the
  gitignored `.env` file with owner-only permissions, and are never returned to the UI.
  Claude subscriptions are managed in the **Subscriptions** tab; new ones are also
  added to an explicit credential pool when one exists.
- **Repositories:** choose a PR provider and remote project, plus an optional API URL
  for self-hosted instances (e.g. `https://gitlab.example.com/api/v4`). You can also
  paste a full GitLab repository URL into Remote project; saving extracts the
  project and API URL automatically. New entries
  receive an automatic name and a managed checkout, cloned on first use with the
  repository's default branch. Existing repository commands, layout, and other
  advanced YAML settings are preserved. Repository changes are blocked while its runs are unfinished.

The workspace updates after saving; the runner drains its current steps and reloads
configuration and credentials. Keep `dat serve` running for automation. After
upgrading to this version, rebuild and restart both the desktop app and CLI once.
Managed checkouts use the provider credential saved in Settings for HTTPS Git
operations, falling back to your existing SSH authentication when no token is set.
Existing local checkouts keep their Git authentication.

Open a running ticket or review and choose **Stop action** to cancel its current
step and end the workflow. Keep `dat serve` running to process the request. Agent
and check containers are removed, open inbox items are closed, and the run is marked
DONE with “Stopped by user”. Worktree files and completed commits are kept.
Stopping does not undo remote changes already sent. You can start a new run manually.

### PR providers

GitHub, GitLab, and Bitbucket Cloud support creating/updating PRs (merge requests
on GitLab), draft status, review requests, comments, approvals, PR lifecycle state,
and CI polling. Fork reviews fetch the provider's PR/MR head ref rather than
assuming the source branch exists in the target repository.

| Provider | Credential in Settings | Remote project | Optional API URL |
|---|---|---|---|
| GitHub | `GITHUB_TOKEN`, or `gh` login | `owner/repository` | `https://github.example/api/v3` |
| GitLab | `GITLAB_TOKEN`, or `glab` login | `group/subgroup/project` | `https://gitlab.example/api/v4` |
| Bitbucket Cloud | `BITBUCKET_EMAIL` + `BITBUCKET_TOKEN`, or `bkt` login | `workspace/repository` | Cloud endpoint |

Use a GitHub token with repository contents, pull request, commit status, and
checks access, or a GitLab personal access token with `api` access. Self-hosted
instances share the configured token for their provider. GitLab requests changes
by removing the user's prior approval and posting an explicit note; it does not
set a blocking review verdict. This difference appears on the review screen.
GitLab file-level feedback is posted as a note naming the file; line feedback uses
diff discussions with revision SHAs. GitHub supports native line/file review
comments and review verdicts. See the provider references for
[GitHub PRs](https://docs.github.com/en/rest/pulls/pulls),
[GitHub review comments](https://docs.github.com/en/rest/pulls/comments), and
[GitLab MR discussions](https://docs.gitlab.com/api/discussions/).

For YAML configuration, repositories may set `project` and `api_url`; when
`project` is omitted, `workspace` plus the repository's configured name is used.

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
| `config/local/<name>/` | Your Settings overrides of that profile (gitignored, diff only) |
| `config/active_profile` | Active profile on this machine (gitignored) |
| `.env` | All secrets: `CLAUDE_TOKEN_<ID>` / `CODEX_TOKEN_<ID>` per subscription, Jira, Bitbucket ([.env.example](.env.example)) |
| `config/credentials.yaml` | Optional: credential pool settings (default: every `CLAUDE_TOKEN_<ID>` and `CODEX_TOKEN_<ID>` in `.env`) |

Profiles deep-merge over `profiles/default`, so a profile only lists what differs.

## Testing

```sh
cargo test                                         # unit tests
cd app && pnpm exec tsc --noEmit                    # app types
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
