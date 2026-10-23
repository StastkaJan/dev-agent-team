# How it works

An overview of the moving parts as they are implemented today. The
[architecture document](ARCHITECTURE.md) has the full design and rationale, and
the [manual](MANUAL.md) covers day-to-day use.

## The pieces

```
           tracker (Jira / local)       PR hosts (GitHub, GitLab, Bitbucket)
                  ▲                                ▲
                  │ REST or acli / bkt / gh / glab │
┌─────────────────┴────────────────────────────────┴──────────────────────┐
│ dat serve  (Rust, crates/dat)                                           │
│   flow.rs    ticket → PR state machine                                  │
│   review.rs  PR review state machine                                    │
│   pool.rs    Claude subscription choice + quota                         │
│   runner.rs  one `docker run` per agent call ──► agent container        │
│   gates.rs   tests / lint / build in a container                        │
│        │                                         └─► dat/proxy (egress) │
│        ▼                                                                │
│   data/state.db (SQLite)  data/worktrees/  data/repos/  data/jobs/      │
└────────▲────────────────────────────────────────────────────────────────┘
         │ reads the DB directly, runs `dat <subcommand>` for anything else
┌────────┴──────────────┐
│ dat-app (Tauri+React) │  tray, inbox notifications, tickets, reviews, settings
└───────────────────────┘
```

- **`dat serve`** is the only process that does work. It polls the tracker
  every 5 minutes, advances every run one step at a time, and runs up to
  `--max-jobs` (default 3) agent containers at once.
- **`dat` subcommands** (`tickets`, `start`, `review`, `settings`, `doctor`, …)
  are short-lived. They are used from a terminal and by the app.
- **`dat-app`** reads `data/state.db` for runs, inbox, usage and quota. It shells
  out to the `dat` CLI for anything that needs credentials (tracker, PR hosts,
  settings, secrets). Answers to inbox items go straight into the DB, and
  `dat serve` picks them up on its next tick.

## Code drives, agents think

Every transition, Git operation, check run, PR and comment is Rust code. An
agent is a stateless `claude -p` run inside a container. It gets a role prompt
(`prompts/<role>.md`, or a package's prompts) plus the task context, and must
answer with JSON matching `schemas/<role>.json`. The host validates the output
and decides what happens next. Loops (review rounds, fix attempts, debates) have
hard caps. Hitting a cap escalates to your inbox instead of looping forever.

### Ticket → PR (flow.rs)

```
DETECTED → TRIAGE ⇄ NEEDS_INFO → PLANNING ⇄ PLAN_REVIEW → CHUNKS
        → CODE_REVIEW → VERIFY → PR_DRAFT → CI_WAIT → UAT → PR_READY → PR_MONITOR → DONE
```

A run starts from **Send to dev team**, from `dat start`, or from your trigger
comment on a ticket in the automation query. It gets its own branch and worktree
(`data/worktrees/<key>`). Chunks are written tests first. Each agent's changes
are committed (`wip(<role>)`), so a failed or quota-interrupted job can be reset
to the last checkpoint. The host runs the repository's `commands` (test, lint,
build) as gates, then pushes and opens a draft PR. After that it waits for CI
and your review.

### PR review (review.rs)

```
DETECTED → REVIEW_CONTEXT → REVIEW_LOOP → MY_REVIEW → REVIEW_WATCH → DONE
```

The host checks out the PR head and merge base, then runs review rounds.
Independent reviewers each use one lens, every finding goes through a verifier,
and a gap hunter looks for what was missed. The result is drafted inline
comments in your inbox. Nothing is posted until you submit. New commits on the
PR start an incremental pass.

Any state can move to **ESCALATED** (needs your direction) or **WAITING_QUOTA**
(no subscription left). Both resume where they left off. The **Workflows** tab
draws both lifecycles and shows which runs are at each step.

## Workflow packages

`packages/<id>/package.json` picks an **engine** and supplies prompts:

- `team`: the full role pipeline above (`config/agents.yaml` + `prompts/`).
- `single_agent`: one lead per phase (triage, work, review) with optional
  read-only helpers. The host still runs gates, publishing and the inbox.

A run records its package ID and version when it starts and keeps them.
Packages are data only: prompts and a manifest, never executable code. See
[Package authoring](PACKAGE_AUTHORING.md).

## Isolation and secrets

- An agent container gets **one** secret, its Claude token, passed in as an
  environment variable. Tracker and Git credentials never enter a container.
  The host does every push, PR and comment.
- Mounts come from the role config: read-only or writable parts of the worktree.
  For example, the implementer cannot edit `tests/`.
- Network access goes through the `dat/proxy` container with a per-job allowlist
  (`egress:` in the role config). The key is removed when the job ends.
- Containers run as your user, non-root, with resource limits and no Docker
  socket.

## Claude subscriptions and quota

`pool.rs` picks a subscription for each job. It skips exhausted ones and
respects each subscription's concurrency limit. Every agent run streams usage
signals back, which update the subscription's 5-hour and weekly utilization and
reset times (`credentials`, `quota_samples` tables). An exhausted subscription
is skipped until its reset. When none is left, runs wait in `WAITING_QUOTA` and
resume automatically.

Subscriptions are `CLAUDE_TOKEN_<NAME>` entries in `.env`. An optional
`config/credentials.yaml` sets per-subscription limits such as `max_concurrent`
or `enabled`.

## State and usage

`data/state.db` is SQLite:

| Table | Holds |
|---|---|
| `events` | Append-only log: every job start/finish (role, model, tokens, cost), state change, inbox answer |
| `issues` | One row per run (ticket key or `<repo>-pr<id>`), current state, context JSON |
| `inbox` | Questions and decisions waiting for you |
| `findings` | Review findings and verifier verdicts |
| `credentials`, `quota_samples` | Subscription state and quota readings over time |

The Usage tab is a set of queries over `events`: cost and tokens per model and
per time bucket, and per run and role ("What it was spent on"). Estimated quota
per job splits the measured rise of each quota window across the jobs that ran
during it, by cost.

Agent transcripts are kept in `data/jobs/<job>/stream.jsonl` and are shown live
in the run detail.

## Configuration layers

```
profiles/default/profile.yaml           base for every profile
  └ profiles/<name>/profile.yaml        team profile (in Git)
      └ config/local/<name>/profile.yaml   your Settings changes (not in Git)
profiles/<name>/repos.yaml              team repositories (in Git)
  └ config/local/<name>/repos.yaml      your repository changes (not in Git)
```

Layers deep-merge. Maps merge, other values replace, and `null` deletes a key or
repository. Settings writes only the difference from the team profile into
`config/local/`. **Reset to team profile** deletes that folder. The active
profile name is in `config/active_profile` (per machine) or `DAT_PROFILE`.

`dat serve` hashes these files plus `.env` and `config/credentials.yaml`. When
the hash changes, it finishes the current steps and reloads.

### Checkouts

Each repository resolves to a source checkout that worktrees are created from:

1. `source:` in the repository entry. A relative path is relative to the
   project folder, and `~/` means your home directory.
2. Otherwise `vcs_defaults.source_dir/<repo name>`.
3. If that folder is not on this machine, a managed bare clone in
   `data/repos/<vcs>/<owner>/<repo>.git`, cloned on first use.

### Credentials

| Service | Order |
|---|---|
| Jira | `JIRA_EMAIL` + `JIRA_TOKEN` → `acli` login |
| Bitbucket | `BITBUCKET_EMAIL` + `BITBUCKET_TOKEN` → `bkt` login |
| GitHub | `GITHUB_TOKEN` → `gh auth token` |
| GitLab | `GITLAB_TOKEN` → `glab` login token |
| Git (managed clones) | provider token over HTTPS (served by `dat git-credential`, never written to Git config) → your SSH key |

`dat doctor` reports which method each service uses on this machine.

### Finding the project folder

`dat` and `dat-app` use `DAT_ROOT` if set. Otherwise they look for the folder
that contains `profiles/default/profile.yaml`: `dat` checks the current directory
first, then both check the folders above the executable. So
`target/release/dat` works from anywhere inside or outside the checkout.

## Code map

| Path | What |
|---|---|
| `crates/dat/src/flow.rs` | Ticket state machine, serve loop, job dispatch |
| `crates/dat/src/review.rs` | Review state machine |
| `crates/dat/src/runner.rs` | Agent containers, proxy, stream parsing |
| `crates/dat/src/pool.rs` | Subscription selection |
| `crates/dat/src/profile.rs` | Profiles, layering, checkouts |
| `crates/dat/src/settings.rs` | Settings read/save, secrets, package install, doctor |
| `crates/dat/src/config.rs` | `.env`, agents, credentials, provider tokens |
| `crates/dat/src/tracker.rs`, `vcs.rs`, `hosted_vcs.rs` | Jira/local tracker; Bitbucket/local and GitHub/GitLab |
| `crates/dat/src/packages.rs` | Workflow package manifests |
| `app/src-tauri/src/main.rs` | App backend: DB queries, `dat` calls, tray, notifications |
| `app/src/*.tsx` | App screens |
