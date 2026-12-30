# User manual

How to install dev-agent-team on your machine and work with it day to day.
For what happens under the hood, see [How it works](HOW_IT_WORKS.md).

## 1. Install

The easiest way is a prebuilt Linux x86_64 release. Each `v*` tag publishes a `.deb`, an
`.rpm`, an `.AppImage` and a tarball on the GitHub release page (built on Ubuntu 22.04;
tested on Ubuntu 22.04, 24.04 and current Fedora). Tags with a suffix (`v0.2.0-alpha.1`)
are pre-releases. They need Docker, but no Rust, Node or build packages.

The app runs `dat serve` itself while it is open (it stays in the tray when you close
the window, and starts at login); its log is `data/serve.log`. A `dat serve` that already
runs for the same folder (the systemd service) takes precedence.

- **AppImage** (one file, no install): `chmod +x dev-agent-team-<tag>-x86_64.AppImage`
  and open it. Needs FUSE 2 (`libfuse2`), or run it with `--appimage-extract-and-run`.
- **deb / rpm**: `sudo apt install ./dev-agent-team-<tag>-amd64.deb` or
  `sudo dnf install ./dev-agent-team-<tag>-x86_64.rpm`. Installs `dat-app` with an app
  menu entry, `dat`, and a systemd user service; to run `dat serve` without the app,
  `systemctl --user enable --now dat-serve`.

AppImage, deb and rpm share the folder `~/.local/share/dev-agent-team` (`.env`, `data/`,
`config/local/`); shipped files there (profiles, prompts, schemas, ...) are refreshed on
each start, so edit those through Settings. Build the images once from that folder:
`dat doctor` prints the exact commands.

To build from source instead:

You need Linux (macOS should work, untested), Docker, Rust (stable), Node 24, pnpm 11
and the [Tauri v2 system packages](https://v2.tauri.app/start/prerequisites/).

```sh
git clone <this repository> dev-agent-team && cd dev-agent-team

# Agent images (one-time, and after changes in images/)
docker build -t dat/agent-base images/agent-base
docker build -t dat/agent-playwright images/agent-playwright
docker build -f images/proxy/Dockerfile -t dat/proxy .

# Build the CLI and the desktop app
cargo build --release
cd app && pnpm install && pnpm tauri build --no-bundle && cd ..

# Secrets file (owner-only)
cp .env.example .env && chmod 600 .env
```

Check the setup at any time:

```sh
target/release/dat doctor
```

Every line marked `FIX` says what is missing and the command that fixes it. The
same check is in the app under **Settings → Workspace → Setup check**; its image, Docker version
and agent network rows are under **Settings → Machines → local → Details**.

## 2. Connect your accounts

Everything can be set from the app. Nothing needs to be typed into YAML.

| What | Option A: token in Settings → Secrets | Option B: CLI login (no token stored) |
|---|---|---|
| Claude or OpenAI | **Subscriptions** tab → Add credential, with an API key | your own plan's login, see below |
| Jira | `JIRA_EMAIL` + `JIRA_TOKEN` | `acli jira auth login --web` |
| Bitbucket | `BITBUCKET_EMAIL` + `BITBUCKET_TOKEN` | `bkt auth login` |
| GitHub | `GITHUB_TOKEN` | `gh auth login` |
| GitLab | `GITLAB_TOKEN` | `glab auth login` |

A token in Settings wins over the CLI login. Leave both email and token empty to
use the CLI. **Settings → Secrets** lists only the credentials your tracker and
repositories need. A row reads "Not set: uses `acli` login" (or `bkt`, `gh`,
`glab`) when the CLI fallback applies. Press **Test connections** to call Jira
and every repository for real.

Tokens are stored in `.env` in this folder (gitignored, owner-only). The app
never shows a saved value again.

**Models: use an API key.** Create one at
[platform.claude.com/settings/keys](https://platform.claude.com/settings/keys)
(`sk-ant-api…`) and paste it in. Set a monthly spend limit there too: dat shows
what each run costs, but has no cost limit of its own yet.

**Your own Claude plan.** `scripts/credentials-add.sh <name>` logs in through the
browser and saves the token from `claude setup-token` in `.env`. First check
that your plan's terms allow it: Anthropic
[asks](https://code.claude.com/docs/en/legal-and-compliance) developers of
products to use API keys. Never add someone else's login. With several
credentials, a run moves to another one when the first runs out
([ADR 0043](adr/0043-api-key-is-the-default-model-access.md)).

**Codex (OpenAI).** An OpenAI API key works the same way. For a ChatGPT plan run `scripts/credentials-add.sh --codex
<name>` (device code login in the agent image; enable device code login in
ChatGPT's security settings if it is refused). It is saved as
`CODEX_TOKEN_<NAME>` in `.env` and shows as "(Codex)" under Subscriptions. It
makes a login just for dat: don't paste your own `~/.codex/auth.json`, since
your codex and dat would both refresh it and get logged out. An agent
whose model starts with `gpt-` or contains `codex` (e.g. `model: gpt-6.1-sol` in
`config/agents.yaml` or a package) runs `codex exec` in the same agent image, on
OpenAI credentials only; Claude models never get one. dat refreshes a ChatGPT
login itself and gives a job only its access token. The egress gets
`api.openai.com` and `chatgpt.com` in place of `api.anthropic.com`. Codex has no
`tools`, `max_turns` or helper subagents: the workspace mounts and
`timeout_secs` bound it.

## 3. Pick your profile

A **profile** describes a team's tracker and repositories. Profiles live in
`profiles/<name>/`:

- `default`: base values every profile inherits (in dat's Git).
- `e2e`: local sandbox for testing (in dat's Git).
- your team's profile: not in dat's Git (`.gitignore` skips it). Put the team's
  `profile.yaml`, `repos.yaml` and `templates/` in `profiles/<team>/` yourself.

Choose yours in **Settings → Workspace → Active profile**. The choice is stored in
`config/active_profile`, which is per machine and not in Git. `DAT_PROFILE=<name>`
overrides it for one process.

### Your changes stay yours

Edits in Settings (tracker queries, packages, repositories) are saved to
`config/local/<profile>/`, not to the team profile. That folder holds only what
differs from the team version, so:

- teammates' updates to `profiles/<name>/` still reach you after `git pull`,
- your tweaks never show up as Git changes,
- **Reset to team profile** (Settings → Workspace) drops your overrides.

To change the profile for everybody, edit `profiles/<name>/*.yaml` and commit it.

### Repositories and checkouts

Add repositories in **Settings → Repositories**: a provider (GitHub, GitLab,
Bitbucket Cloud) and the remote project (`owner/repo`, `group/sub/project`).

The team works in its own Git worktrees. They are created from a checkout:

- If the profile points at a local clone (`source:` or `vcs_defaults.source_dir`)
  and that folder exists on your machine, it is used.
- Otherwise the app clones the repository into `data/repos/` the first time it is
  needed. It uses your provider token over HTTPS, or your SSH key when no token
  is set.

So a team profile can mention someone's local paths and still work for you.

### Where the tests are (`layout`)

A repository's `layout` tells the roles which files are tests. The test author can't change
source files, and the implementer can't change tests.

- Directories (the default): `layout: {src: src, tests: tests}`. QA writes `{tests}/qa`.
- Tests beside the code (Go, `*.test.ts`): `layout: {src: '.', tests: '**/*_test.go'}`.
  - Tests are the files that match the glob. Every other file is source.
  - QA writes a top-level `qa/`.
  - After each job, dat puts back any change a role made to the other role's files, and
    the role's next job is told which files went back.
  - The implementer's `.gitignore` edits stay only when they can't make git ignore anything
    (negations, comments, removed rules). Any other edit is put back.
  - Workers need this dat version to run such repositories.
  - **Limit: the test author can write only files that match the glob.** Test fixtures that
    don't match, such as `testdata/` files or a config file a test loads, are source. The
    test author's copy is put back, so the manager has to give the fixture to the
    implementer. That works for a fixture or two; a ticket that is mostly fixtures fits a
    directory layout better.

## 4. Run it

```sh
target/release/dat serve     # orchestrator: keep it running (terminal, tmux or a systemd user service)
target/release/dat-app       # desktop app; closing the window hides it to the tray
```

`dat serve` does the work. The app shows state and takes your decisions. Both find
this folder on their own when started from it (or from `target/release/`). Set
`DAT_ROOT=/path/to/dev-agent-team` to run them from elsewhere.

### Run a second checkout on your real data

Each checkout is its own root: its `data/` (state.db, repos, worktrees) and
`config/local` (your profile, `active_profile`). An app built in a second checkout,
such as a `refactor` worktree, shows that checkout's data, usually test data: no
repos, no connections, test cards in Needs you. Nothing is lost; it reads another folder.

To run the second checkout's build on your real data:

1. Stop the running one: `systemctl --user stop dat-serve` and quit the app. Only one
   `dat serve` may use a state.db, and one root per Docker host owns `dat-proxy`.
2. Back up the database, since a newer build may change it:
   `python3 -c "import sqlite3; sqlite3.connect('data/state.db').backup(sqlite3.connect('data/state.db.bak'))"`
   in the main checkout.
3. In the second checkout, move its own `data/` and `config/local` aside and link the
   real ones: `ln -s /path/to/main/data data`, `ln -s /path/to/main/config/local config/local`,
   then copy `config/active_profile`.
4. Point the service at it with a drop-in,
   `~/.config/systemd/user/dat-serve.service.d/override.conf`:

   ```ini
   [Service]
   WorkingDirectory=/path/to/second
   Environment=DAT_ROOT=/path/to/second
   ExecStart=
   ExecStart=/bin/bash -lc "exec /path/to/second/bin/dat serve"
   ```

   Copy `target/release/dat` to the second checkout's `bin/`, then
   `systemctl --user daemon-reload && systemctl --user start dat-serve`, and start
   `target/release/dat-app` from the second checkout.

To go back, delete the drop-in, `daemon-reload`, restart `dat-serve`, and start the
main checkout's app. The e2e scripts build their own temp roots from the tracked
`profiles/e2e`, so they keep working with the links in place.

On Linux, `scripts/install-desktop.sh` does this for you: an app menu entry for
`dat-app` and a systemd user service for `dat serve` that starts at login and
restarts on failure. The service runs a copy in `bin/`, so a rebuild can't crash it:
after one, run `scripts/install-bin.sh` and `systemctl --user restart dat-serve`
(`scripts/update.sh` does both). Logs: `journalctl --user -u dat-serve -f`. Remove both with `--uninstall`.

To update, run `scripts/update.sh`. It pulls, rebuilds `dat` and the app,
rebuilds the Docker images whose sources changed, waits until no job is running,
then restarts the `dat-serve` service and the app. `--now` skips the wait
(running jobs are interrupted). By hand: rebuild (step 1), quit the app from the
tray, stop `dat serve` when no job is running, then start both again.

## 5. Daily work

### My tickets

Your tracker backlog (profile `backlog_jql`), with search and filters for project,
priority, status and team state. Ticket runs that are in progress are listed at
the top.

- **Send to dev team** starts a run. Choose a workflow package, then optionally
  turn on helpers and add instructions.
- Or comment the trigger keyword (default `@dat`) on the ticket in Jira.
  Only your own comments count. To use another word, set `tracker.trigger_keyword`
  in the profile.
- Click a ticket for its description and comments. Click the team state to
  follow the run.

### Reviews

Open PRs where you are a requested reviewer, across all repositories. Running
team reviews are listed at the top.

- **Review with team** starts a review run.
- When it finishes, the inbox has a **PR review** item. Open the review to
  edit, delete or add inline comments, then choose Approve, Request changes,
  Comment only or Skip. Nothing is posted before you submit.
- With `review.auto` on (Settings → Packages), new review requests start on
  their own.

### Inbox

Everything that waits for you, with a desktop notification:

| Item | What to do |
|---|---|
| Needs info | Answer the questions; triage continues |
| Plan review | Approve or write corrections (big tickets only) |
| Escalation | Give direction, **Retry**, or **Stop** |
| PR ready | The PR is up for your review; dismiss when seen |
| PR review | Open the drafted review (see Reviews) |

### Run detail

Click any run to see its state, timeline, every agent job (with the live
transcript), findings, cost, tokens and estimated quota used. **Stop action**
cancels the current step and ends the run. Files and commits are kept, but
anything already posted remotely stays.

### Workflows

One row per workflow (package × ticket/review) with its model, number of steps,
running runs and escalations. Click a row to see the flow step by step and which
runs are at each step.

### Usage

Cost (API list-price equivalent) and tokens per model, the subscription quota
over time, and **What it was spent on**: per run and action (agent role), or
per action across all runs.

### Subscriptions

Each Claude subscription with its state and 5-hour and weekly quota. **Refresh
now** re-reads the quota (one tiny Haiku call each). Add a subscription, or
replace or remove its token, here.

## 6. Workflow packages

A package decides how a run works:

- **Dev team** (`team`): specialist roles, tests first, multi-round review.
- **Opus light** (`opus-light`): one Opus lead does the work, optionally with
  read-only helpers.

Install more from Git in **Settings → Packages**, or write your own: see
[Package authoring](PACKAGE_AUTHORING.md).

## 7. Project stacks (boxes)

Some projects can only be tested with their whole docker-compose stack (database,
queue, search, ...). Give such a repository a `stack:` block and every run gets its
own **box**: a Sysbox container with its own Docker daemon. The stack runs inside
it, and the gates (`setup`, `test`, ...) run through `compose exec`. Repositories
without `stack:` behave as before.

```yaml
my-app:
  vcs: gitlab
  project: my-org/my-app
  stack:
    compose: docker-compose.yml        # or `dockerfile: path/Dockerfile`
    service: app                       # where gate commands run
    workdir: /var/docker/backend       # optional
    user: "1000"                       # optional, uid[:gid]
    preload_images:                    # copied from this machine's image store
      - atlas-rabbit
      - {image: atlas-app, context: _docker/app, build_args: {DOCKER_UID: "1000"}}
    files: [.env.local, "backend/src/*/config/config.local.neon"]
    cache: {app: [/root/.cache/composer]}  # service dirs kept between runs (package caches)
    prepare: |                         # runs in the box before `compose up`
      docker network inspect intranet >/dev/null 2>&1 || docker network create intranet
    memory: 10g                        # defaults 8g / 4 CPUs
    cpus: 8
    max_boxes: 2                       # per repository, default 2
    network: proxy                     # or `open`; default proxy (see below)
  egress: [repo.packagist.org]         # agent containers; boxes too in `proxy` mode
  commands:
    test: php vendor/bin/codecept run
```

- `files:` are mounted read-only into the box from your source checkout. They never
  appear in the worktree that agent containers mount, so an agent holding a Claude
  token never sees them. Every match must be git-ignored. Entries are file paths or
  globs: magic pathspecs (`:(exclude)…`, `:!…`) are refused, and so is an entry that
  matches more than 50 files (a directory matches everything ignored below it). This is not a guard against
  exfiltration: gate commands are written by agents and run in the box, so a gate
  could copy a secret into the worktree or print it. Put only test credentials there.
- A `preload_images` entry with a `context` follows the branch: if the branch changed
  that folder, the image is built inside the box and never reaches your image store.
  Otherwise your own image is copied in.
- Each box has its own internal network (`dat-box-<key>`) with an isolated gateway, so
  your LAN, VPNs, other boxes, agent containers and services listening on your machine
  are out of reach in both modes. How the box reaches the internet is set per
  repository by `stack.network`:

  | | `proxy` (default) | `open` |
  |---|---|---|
  | Way out | `dat-proxy`, like agent containers | the box's egress container (`dat-egress-<key>`) |
  | Reachable | Docker Hub, the package registries dat knows, and the repository's `egress:` hosts; HTTPS, plus plain HTTP GET/HEAD | any public host, any port |
  | Tools | must honour `HTTPS_PROXY` (dat sets it in the box, for inner containers and builds, and keeps the compose services in `NO_PROXY`) | work as on your machine, no proxy settings |
  | `egress:` | the box's allowlist (and the agents') | the agents' allowlist only |

  **The trade-off.** Gate commands are written by agents and run in the box next to the
  code and the `files:` secrets. In `proxy` mode they can only send that to the hosts
  on the allowlist, so agent-written code can't ship your `.env` or the source to an
  arbitrary server. In `open` mode they can, to any public host: choose it only for a
  project whose tools fight proxies, and treat everything in its box as reachable by
  anything a gate runs. Tools that need it: `pecl install` ignores the proxy, and composer can
  fall back to `git clone` over ssh. Setting
  `network: open` with an `egress:` list is fine: `egress:` still limits that repo's
  agent containers.

  What `open` blocks, exactly: the egress container drops traffic to private addresses
  (`10/8`, `172.16/12`, `192.168/16`), CGNAT (`100.64/10`), link-local, loopback,
  benchmark and multicast ranges, to its own uplink subnet, and to the IPv4 addresses
  your machine had **when the egress container started**. All IPv6 is dropped. What it
  does not block:
  - a public IPv4 address your machine gets later (until the box's egress container is
    recreated), and the machine's IPv6 addresses aren't listed (IPv6 is dropped as a whole);
  - your router's public (WAN) address: hairpin traffic to it can reach services you
    port-forward;
  - public destinations your machine routes through a VPN (a full tunnel, or a
    corporate VPN with public address ranges): only private and CGNAT VPN addresses are
    blocked;
  - DNS: 1.1.1.1 and 8.8.8.8 are only the default resolvers, any public resolver works,
    and DNS tunnelling is one more way to send data out.

  Traffic from an `open` box leaves from your own public IP address, as if you sent it.
  A host that is only on a private network (an internal registry on a VPN) can't be
  reached from a box in either mode.

### Private registries (`registries:`)

A repository without a box whose gates install from a private npm or composer registry lists
it on its entry; the token stays in dat's secrets (`.env`) and only dat-proxy uses it:

```yaml
  registries:
    - {name: gh, kind: npm, url: https://npm.pkg.github.com, secret: NPM_GH, scope: "@acme"}
    - {name: packagist, kind: composer, url: https://repo.packagist.com/acme, secret: PACKAGIST}
```

A secret with a `:` (`token:<token>` for Private Packagist) is sent as HTTP Basic, else as
`Bearer`. The gate container gets mirror URLs only (`http://dat-proxy:3129/<job>/<name>/`, read
only): npm through `npm_config_registry` or `npm_config_@scope:registry`; composer has no env for
repositories, so its setup command adds `$DAT_REGISTRY_<NAME>` itself, e.g.
`composer config -g secure-http false && composer config -g repositories.acme composer "$DAT_REGISTRY_PACKAGIST" && composer install`.
Lockfile URLs on a private host go through the mirror only for an unscoped npm registry.
Repositories with `stack` don't get the mirror yet ([ADR 0023](adr/0023-private-registries-via-mirror.md)).

### Agent shell (`agent_shell`)

Normally agents only see their gates' results after a job. With `agent_shell: true` (needs
`compose`) the agents that have the `Bash` tool and an egress allowlist (not the pentester,
which has none) can run commands in their run's stack while they work, with `dat-box`:

```
dat-box [--service <svc>] [--timeout <secs>] -- '<shell command>'
```

- The command is **one quoted argument**. It runs as `sh -c` through `compose exec` in the
  service (default `stack.service`, with its `workdir` and `user`) and streams its output;
  the exit code is the command's (124 timed out, 125 a dat error).
- The default `--timeout` is 480 s and the most is 1680 s. That leaves 120 s under the agent's own
  Bash limits, which dat raises to 600000 / 1800000 ms for these jobs. Codex jobs (a 600 s
  command limit dat can't raise) are capped at 480 s, and their prompt says so.
- The first call of a run starts the box (images, `compose up`), which can take minutes; the
  client shows the box progress while it waits. Calls of a run go one at a time, together
  with the gates.
- The agent's role keeps its write limits. After every call, files under the role's
  read-only paths (`{tests}` for the implementer, `{src}` for the test author, the whole
  tree except the writable paths for `mode: ro` roles) that were changed, created or deleted
  are put back, and the client says which. Git-ignored files are not checked, unless the
  agent un-ignores one (by editing a writable `.gitignore`): then it is removed. Known limit:
  a repository that already sits nested under a read-only path is not checked inside. If
  the read-only paths can't be put back when the job ends, the job fails and its worktree is
  reset to its last commit; until that reset works, no new box shell starts on it.
- When a job that ran `dat-box` ends, every container in the box is stopped (every service,
  called or not, and whatever the agent left running in them), the worktree is swept and the
  read-only paths are put back; the next gate or call starts the stack again. A box that can't
  be stopped is removed; if that fails too, the job fails as above. If dat (or the worker
  daemon) dies during a shell job, or a close can't finish, the worktree is not used again
  (no git, gate or job) until its box is stopped and it is reset to its last commit.
- A job's commit never takes changes to its role's read-only paths: something else made them
  (say a service a gate started), so they go back to the job's start first
  (`readonly_put_back` in the timeline counts them).
- Each call shows in the run timeline (`$ command in service: exit N (Ns)`, with
  `reverted: …`), and the job end as `box shell closed`. Events carry the command
  (redacted, 500 characters), never the output.

**Secrets.** `agent_shell` makes every file in `files:` readable by agents, and by any code
they write; with `network: open` that code can send them to any public host. Put only dev
values and scoped tokens there. Two helps:

- A `files:` entry can be `{path: .env.local, from: ~/.config/dat/my-app/box.env.local}`: the
  box mounts the file `from` (on this machine, a regular file, mode 0600 or 0400) at `path`
  instead of the checkout's one. Make it a copy of `.env.local` holding only box-safe
  values, e.g. a read-only deploy token instead of your personal one. `path` must be
  git-ignored and has no globs. `dat doctor` and box start refuse a `from` with other modes.
- Before output reaches an agent (shell output and gate failures) dat replaces secret-looking
  values of the `files:` with `[redacted]`: values of `KEY=VALUE`, `key: value` and
  `"key": "value"` lines, at least 8 characters and not a number, boolean, path or plain
  word (one kind of character, under 12: `development`, `database`); a quoted value over
  several lines counts line by line. JSON strings are decoded first, and values are also
  matched as PHP's `json_encode` prints them (`\/`). This catches stack traces and config
  dumps, not deliberate encoding. If a mounted file can't be read, a call is refused and a
  gate's output is withheld (`dat stack down <key>` gets a box with today's files). A box made
  by an older dat, which didn't record what it mounted, is rebuilt the next time it is used. A file replaced by rename while its box runs (editors that save
  that way, checkout files and `from` files alike) is redacted with its new values only.

`dat doctor` prints a `warn` per `agent_shell` repo listing the files agents can read.

On a worker, the box shell runs in the worker daemon next to the agent container; a job's
`files:` (including `from` files) are shipped before it starts, so edits made during a job
apply from the next one. The socket lives under `data/jobs/<id>.box` (`data/b/<hex>` when
that path would be too long) and goes away with the job; ones a crash left are removed when
dat (or the worker daemon) starts.

### One-time worker setup

1. Docker 28 or newer (isolated network gateways), and [Sysbox](https://github.com/nestybox/sysbox) (runtime
   `sysbox-runc`).
2. Build the box image, `docker build -t dat/box images/box`, and for `network: open`
   repositories also `docker build -t dat/egress images/egress`. The box Dockerfile pins the
   inner Docker to a minor version and digest (`FROM docker:29.9.2-dind@sha256:…`). To
   bump it, run `docker pull docker:<new>-dind`, read the digest with
   `docker image inspect --format '{{index .RepoDigests 0}}' docker:<new>-dind`, edit both
   in `images/box/Dockerfile`, rebuild, and run
   `DAT_BOX_TESTS=1 cargo test -p dat box_runs_compose`.
3. Mount the worktrees folder `nosuid,nodev` (the box can write files as root there).
   Use absolute paths; from the dat checkout:
   ```
   mkdir -p data/worktrees
   sudo mount --bind -o nosuid,nodev "$PWD/data/worktrees" "$PWD/data/worktrees"
   echo "$PWD/data/worktrees $PWD/data/worktrees none bind,nosuid,nodev 0 0" | sudo tee -a /etc/fstab
   ```
   The fstab line keeps it across reboots. Box repos refuse to run without it.
4. Build the project's own images on this machine as its README says, then
   `dat stack images <repo>` prints the `docker build` commands (with the
   `dat.context` label) for the `preload_images`.
5. Set `boxes.memory_budget` (see Limits) so that each box repo's `stack.memory` fits.

### Setting up a compose project

1. Clone the project and get it running on this machine as its README says: build its images,
   and put its git-ignored config (`.env.local`, local config files, ...) in place.
2. Write its repo block in a YAML file, like [`docs/stacks/example.yaml`](stacks/example.yaml):
   - `compose`, `service` (where tests run) and `workdir` from the project's compose file;
   - `preload_images`: every image the compose file uses that is built locally, not pulled;
     give one a `context` when the branch may change its Dockerfile;
   - `files`: the git-ignored files the stack needs (`{path, from}` for a box-only copy);
   - `prepare`: anything the compose file expects to exist already, such as external networks;
   - `network: open` only if its tools ignore `HTTPS_PROXY` (see the trade-off above);
   - `commands`: `test` (and `setup`, `lint`, ...) as run inside `service`.

   `$UID`, `$GID` and `$SOURCE` in the file are filled in by the script below.
3. Run `scripts/setup-stack.sh <repo> <block.yaml> <checkout>`. It merges the block into
   `config/local/<profile>/repos.yaml` (other repos stay), checks that each `files:` entry
   exists in the checkout, does steps 2 and 4 of the worker setup, prints the step 3 commands
   if the mount is missing, and runs `dat doctor`. Re-run it without the block once the repo
   is configured.
4. Try a gate by hand on a worktree of the base branch:
   `dat stack gate <repo> test --worktree <dir>`, then `dat stack down <key>`.

`dat doctor` checks all of this for repositories with `stack:`. It also fails on a
Docker older than 28 for every profile, and warns (`warn`, exit code unchanged) when a
`--subnet` in `stack.prepare` overlaps `dat-agents` or an existing `dat-box-*` network,
or when a repo without a box sets `setup_host`.

### Limits

Local settings (`config/local/<profile>/profile.yaml`):

```yaml
boxes:
  memory_budget: 16g   # total `stack.memory` of running boxes; default half of RAM
  max: 2               # boxes running at once on this machine
```

When a limit is reached the gate waits: a `box_waiting` event names the boxes holding
the capacity, and admission is retried every 15 s for up to 2 hours. A box that can
never fit (its `stack.memory` is over the budget, or `max` is 0) fails at once, and
the run escalates. Boxes left by `dat stack gate` count too; remove them with
`dat stack down <key>`.

Failures on the worker's side (inner daemon won't start, a preload image is missing,
an image can't be loaded) escalate the run. Failures that may come from the branch
(its Dockerfile or compose file, `prepare`, `compose up`) go back to the agent as the
gate `box`.

**Residual risk:** a repository's cache volumes are reused between runs, and box root
can write to them. A previous run of the same repository could leave tampered layers or
pulled images there for the next run. Preloaded images are matched by image ID, which
doesn't re-verify their layers on disk. The `cache:` dirs live in the same volume, so a run
can leave tampered packages there for the next run of that repository. Runs of other
repositories never share a volume.

If an `open` box's egress container is gone, the next gate command recreates it and
resets the box's route; a `proxy` box gets `dat-proxy` reconnected. Changing a repo's
`stack.network` rebuilds its boxes on their next gate.

### Commands

| Command | Does |
|---|---|
| `dat stack gate <repo> <gate> --worktree <dir> [--key K] [--base SHA]` | Run `setup`, `test` or `green` in a box, creating it if needed |
| `dat stack ls` | Boxes on this machine: key, repo, memory, cache volume, state (hand-started boxes are marked `(manual: dat stack down <key>)`), then a `budget X GiB, used Y GiB, boxes N/max` line |
| `dat stack down <key>` | Remove a box and clean up its worktree; prints `removed <key>`, or `no box <key>` and exits 1 |
| `dat stack images <repo>` | Build commands for the preload images |

Boxes made by `dat serve` are removed automatically once the run leaves the gate
states. Boxes started by hand with `dat stack gate` are not touched by serve: remove
them with `dat stack down <key>`. Teardown checks the worktree from the host; if
root-owned or setuid files are still there after a fixer pass, it fails. During a
gate that escalates the run. From the reaper it is logged, recorded as
`box_teardown_failed` (once per distinct error; the last one is in
`data/boxes/<key>/last_error`), and retried after 1, 2, 4 … minutes, at most every
30 minutes.

## 8. LAN workers

A worker is another Linux PC on your network that runs a ticket's agent jobs, gates and
box for this laptop. The laptop keeps the tracker, the database, your git credentials, the
push and the pull request. The worker gets no clone of your project and no credentials.

### Before you start

On the PC, once:

1. Make ssh log in with a key, no password: `ssh-copy-id you@<pc-ip>`, then run
   `ssh you@<pc-ip>` once by hand to accept the host key. Setup uses `BatchMode=yes`, so it
   can't answer prompts.
2. It is Linux with the same CPU architecture as this laptop (for example both x86_64).
3. Docker 28 or newer is usable by your user (`sudo usermod -aG docker $USER`, then log in
   again). Sysbox and git are installed.
4. The worker folder has `data/worktrees` on a `nosuid,nodev` mount. Setup prints the exact
   `mount` and `/etc/fstab` lines; `/tmp` usually already qualifies.

### Add a worker

Workers are yours only. They live in `config/local/<profile>/profile.yaml`, never in a team
profile:

```yaml
workers:
  desk-pc:
    ssh: mrc@desk-pc.lan        # user@host[:port]; your ssh key must log in without a password
    root: ~/dat-worker          # dat's folder on the worker
    jobs: 3                     # agent jobs at once there
    drain: false                # true: no new runs; runs already there finish
```

You can also run `dat worker add desk-pc --ssh mrc@desk-pc.lan --worker-root ~/dat-worker`,
or use Settings → Workers in the app.

### Set it up

`dat worker setup desk-pc` does this over ssh, and running it again is safe:

1. It checks the worker: Linux, Docker 28 or newer usable by your user, Sysbox, git,
   setsid, and `<root>/data/worktrees` on a `nosuid,nodev` mount.
2. It copies this laptop's `dat` to the worker when the versions differ. It copies only for
   the same CPU architecture, and only to `~/.local/bin/dat` or into the worker root. A `dat`
   anywhere else stays as it is, and setup tells you what to install.
3. It builds `dat/box`, `dat/egress`, `dat/proxy`, `dat/mcp` (the MCP forwarder for live
   MCP calls), `dat/agent-base` and `dat/agent-playwright` on the worker from
   this laptop's `images/`. `dat/proxy` and `dat/mcp` are built from this laptop's
   `dat-proxy` and `dat-mcp` binaries, so only for the same CPU architecture. Each build
   context is piped over your own ssh login to the worker, never over the daemon's
   connection. Images that are already up to date (their
   `dat.setup` label matches this laptop's context) are skipped. `--images check` only
   reports missing and out-of-date images and builds none.
4. Only then does it (re)start the worker's daemon. A daemon still running another `dat`
   (setup just copied one, or a package upgrade replaced it) is restarted only when no ops
   are running there; otherwise setup warns and leaves it. A daemon too old to answer status
   is not restarted automatically: setup warns, and `--restart` restarts it. `--restart` also
   restarts a daemon regardless of running ops, even when `dat` is current. If an image
   failed to build, setup fails and leaves the old daemon running.
5. With `--systemd`, it installs `~/.config/systemd/user/dat-worker.service`. To keep the
   service running after you log out, run `loginctl enable-linger` on the worker.

Setup never runs `sudo`. When something needs it, setup prints the exact command, for example:

- `sudo usermod -aG docker $USER`, then log in again;
- the Sysbox install;
- `sudo mount --bind -o nosuid,nodev <root>/data/worktrees <root>/data/worktrees`, plus
  its `/etc/fstab` line.

If setup can't find `dat` after the copy, the PC's `~/.local/bin` isn't on PATH for ssh
commands (common on Debian and Ubuntu). Add `export PATH="$HOME/.local/bin:$PATH"` to the
PC's `~/.bashrc`, or give the worker a `command:` with dat's full path (open the config file
in the app, or edit `profile.yaml`):

```yaml
command: [ssh, you@<pc-ip>, /home/you/.local/bin/dat, --root, /home/you/dat-worker, worker, rpc]
```

`dat worker check desk-pc` runs the same checks without changing anything. `dat doctor`
has a line per worker.

A worker whose images aren't the ones this laptop's setup builds (missing, unlabelled, or
built from another `images/`) takes no runs that need them. A run needs `dat/agent-base`
(workflow packages' roles run in it), its agents' images (`config/agents.yaml`, and each job's
own image) and `dat/proxy`. A repository with `stack:` also needs `dat/box` and `dat/egress`,
and a run that makes live MCP calls (a role or repository with `mcp:`) also needs `dat/mcp`;
prefetch-only runs don't. `dat worker check` and `status` show every such image as `stale`; `dat hosts`
and the app's Host list show the worker as unavailable with the reason; and a run placed
there waits in `WAITING_HOST` with
``images out of date on desk-pc (dat/agent-base) — run `dat worker setup desk-pc` ``. Each
new agent job on a worker checks this too before it starts; a job already running there is
followed to its end. Run the setup; the waiting run goes on at its next probe. If the
worker's Docker doesn't answer, the run waits with "couldn't check the images on …" instead.
A laptop without `images/` can't tell, and doesn't check.

`dat/proxy` is built from this laptop's `dat-proxy` binary. A worker is judged against
`images/proxy/dat-proxy` when the bundle has one: when that file changes (a laptop update),
every worker shows `dat/proxy: this laptop's dat-proxy changed` until you run
`dat worker setup <name>` again. Without it, a worker is judged against the binary its last
setup built from (kept per worker), so a rebuilt `dat-proxy` beside `dat` counts only once
setup has run with it. An image setup has no context for here fails its step but
doesn't stop the daemon restart.

The worker's owner decides how much of their PC dat may use, in
`<root>/config/local/worker/profile.yaml` on the worker. The laptop can't raise these limits:

```yaml
boxes:
  memory_budget: 16g
  max: 2
jobs_max: 2   # reported by `dat worker status`; enforced once runs are placed automatically
```

### In the app

Settings → Workers lists your workers. You can add, edit and remove them in place, and
**Save workers** writes only the `workers:` block of your local file. If that file changed on
disk since the tab loaded (an editor, or `dat worker add`), the save is refused with
"changed outside the app — reload". **Open config file** opens the file itself, for anything
the form doesn't cover. **How to add a PC** opens a short checklist of what the PC needs
and the steps above.

While the tab is open, each worker's status refreshes every 30 seconds: reachable (and the
round trip), dat's version, Docker, Sysbox, boxes and jobs, and which repositories can run
there. Each row has these actions:

- **Test connection** runs `dat worker check` and shows its results under the row.
- **Set up** runs `dat worker setup` and streams it into a panel.
- **Drain** or **Undrain** saves the worker's `drain:` flag.

The run detail shows each run's machine: this laptop, or a worker.

### Paired workers (no SSH)

A PC with no SSH access and no open ports can be paired instead: its connector keeps a room on a
`dat-relay` ([relay](relay.md)) and, optionally, listens on a LAN address. The flow and the
supported envelope (link floor, sizes, limits) are in [features/workers.md](features/workers.md).
Install dat on the PC itself, with no SSH from the laptop, from the release tarball of the
laptop's release (`dev-agent-team-v<version>-linux-x86_64.tar.gz`; here worker root
`/home/owner/dat-worker`): unpack it anywhere, then run

```sh
<unpacked>/dev-agent-team/target/release/dat --root /home/owner/dat-worker worker setup --local --systemd
```

It checks Docker, Sysbox, git and the mount, installs the release into its home
(`~/.local/share/dat-worker` by default; `$DAT_WORKER_HOME`, else `$XDG_DATA_HOME/dat-worker`,
overrides it), builds the images, writes and starts both units (`dat-worker` and
`dat-worker-connector`) and says whether linger is on. Re-running it from a newer tarball is
safe and waits for no job: it refuses while jobs run, so run it again when they end. A worker set
up before with an older dat (a v2 install, or an old checkout) runs a daemon without
self-update: `setup --local` refuses while that daemon runs and prints the conversion procedure
(drain the worker on each laptop, stop its daemon once no job runs there, run `setup --local`
again). Re-run it with the same environment (the same `DAT_WORKER_HOME` or `XDG_DATA_HOME`, if
you set one), or it installs into another home. A tarball install puts no `dat` on `PATH`: the
`dat` of the commands below is the installed one, `<home>/current/dev-agent-team/target/release/dat`
(or put that directory on `PATH`). A hosted relay needs a machine token from an org admin; see "Org tokens (`dat org`)" below.

On the worker (the owning user, after `loginctl enable-linger $USER`). These commands act on the
worker's own root, so each names it: `dat --root /home/owner/dat-worker worker …` (below,
`dat --root <worker root> worker …`).

| Command | What it does |
|---|---|
| `dat --root <worker root> worker connector relay init <url> [--force] [--token-file <f>]` | makes the room secret; prints the room and the `--allow-room` line for a self-hosted relay. On the hosted relay pass the machine token's file (`-`: stdin) instead: it is kept in `relay.json`, the line printed is the token's, and the file can be deleted. `--force` makes a new room, so every laptop then needs `--update-endpoints`; a stored token stays |
| `dat --root <worker root> worker connector relay token --token-file <f>` | replaces the machine token; the room and its secret stay, so the pairing is untouched |
| `dat --root <worker root> worker connector relay show` | the relay URL, the room, the token's id and expiry, and the last relay event with a `fix:` line for 4411 (token revoked or expired: mint a new one, then `relay token`), 4412 (the relay can't reach its org: none needed) and 4402 (over a room quota); never the secret or the token |
| `dat --root <worker root> worker setup --local [--systemd] [--images build\|check] [--allow-downgrade] [--yes] [--json]` | run from an unpacked release tarball: installs that release, builds its images, writes and starts both units; reports linger. `--images check` only reports the images; `--allow-downgrade` installs an older release than the installed one; `--yes` answers its prompts (without a terminal they are refused) |
| `dat --root <worker root> worker connector --systemd` | installs and starts `dat-worker-connector.service` (and `dat-worker.service` if missing); reports linger. On a worker running a release that `setup --local` installed it changes nothing: that command manages the units |
| `dat --root <worker root> worker connector serve` | runs the connector (what the unit runs) |
| `dat --root <worker root> worker connector rekey [--keep-ops] [--yes]` | a new worker key; removes every controller and cancels their ops (`--keep-ops` leaves them to end) |
| `dat --root <worker root> worker pair [--replace] [--endpoints] [--direct <ip:port>] [--json]` | a 5-minute code, then waits for the owner's `y`. `--replace` pairs another laptop and revokes the current one; `--endpoints` prints a code with no secret, for `--update-endpoints`; `--direct` sets the direct address in the code (default: the first non-wildcard `connector.listen` entry, else this machine's Tailscale IP on a wildcard entry's port when `tailscale ip -4` answers) |
| `dat --root <worker root> worker controllers [rm <name> [--keep-ops]]` | lists the paired laptops, or revokes one and cancels its ops |
| `dat --root <worker root> worker update [--to <version>] [--allow-downgrade] [--yes] [--now]` | self-update: to the release a laptop last asked for, or `--to`. Images are built first and jobs keep running; it then waits for an idle moment (`--now`: refuses new jobs at once and waits for the running ones to end). No running job is ever killed. An older release needs `--allow-downgrade`, and `--yes` when the installed release forbids going back. Refused while the update settings are invalid (the cancel, `--to` the installed version, still works) and on a worker that needs a manual repair: run `setup --local` from a release tarball there |
| `dat --root <worker root> worker update status [--json]` | the current and previous release, the update in progress, failed releases, the `dat-worker-update` unit and linger; reads `update/state.json` only (`--json` prints it). An apply's log: `journalctl --user -u dat-worker-update` |

The worker's own `config/local/worker/profile.yaml` takes the optional direct path and the update settings:

```yaml
connector:
  listen: ["192.168.1.20:7790"]   # empty: relay only; 0.0.0.0 needs an explicit entry
update:
  auto: true                      # false: only `dat worker update` updates the worker
  source: https://github.com/StastkaJan/dev-agent-team/releases/download   # https://, or http:// to 127.0.0.1 or [::1]
```

A `source` that is neither `https://` nor `http://` to `127.0.0.1` or `[::1]`, or an `update:`
block that doesn't parse, turns automatic updates off; `update status` says why, and
`dat worker update` is refused until it is fixed, except the cancel (`--to` the installed version).

A laptop on a newer release asks its paired worker for that release; the worker downloads it,
builds its images, and swaps once idle. A download or build that fails for a passing reason (the
network, the release source) is retried for up to 6 hours; a bad signature, version or hash, or a
build that fails the same way twice, fails at once. A release that doesn't come up healthy is
rolled back and marked failed (`--to` it to try again), or, when it forbids going back, leaves the
worker for a manual repair. `dat worker update --to <installed version>` cancels the update in
progress (until it is being applied). Details: [features/workers.md](features/workers.md#self-update).

On the laptop:

| Command | What it does |
|---|---|
| `dat worker add <name> --pair <code> [--jobs N] [--json]` | pairs and saves the entry; `-` reads the code from stdin; `--replace-key` replaces the key of an existing entry whose worker was re-keyed |
| `dat worker add <name> --update-endpoints <code>` | a new relay room or address for the same pinned worker |
| `dat worker rm <name>` | removes the entry and unpairs best effort |

A paired entry looks like this in `config/local/<profile>/profile.yaml`. Pairing writes it;
don't edit it by hand (the app shows it read-only):

```yaml
workers:
  desk-pc:
    paired:
      key: "base64 worker key"       # the pin
      relay: wss://relay.example
      room: "AAAAAAAAAAAAAAAAAAAAAA"
      direct: 192.168.1.20:7790      # optional
    root: /home/owner/dat-worker
    jobs: 3
```

`paired` cannot be combined with `ssh` or `command`. `dat worker status` and `check` show `via`
(relay or direct) and the round trip.

### Choosing the machine

Every Flow run records the machine it runs on: `local` (this laptop) or a worker. Without
`--on`, the run goes where `run_on` says. Set it in `config/local/<profile>/profile.yaml`
for all repositories, or per repository in `config/local/<profile>/repos.yaml`:

```yaml
# profile.yaml
run_on: desk-pc

# repos.yaml
calc:
  run_on: local
```

The repository's `run_on` wins over the profile's, and the profile's over `local`. The team
files refuse `run_on`: where a run goes is your choice only. A run with no repository yet
uses the profile's `run_on` until its repository is known.

Say it per run with `--on <local|worker>` on `dat start`, `dat start-chat` and `dat review`.
`dat hosts [--json] [--repo <name>] [--review]` lists the machines (this one first) and
which one is the default (`--review` is accepted for older apps and changes nothing). PR reviews
go wherever `run_on` or `--on` says too. Their diffs are always computed on this machine from
pinned commits, so posting your review and the Code review pane work while the worker is off.
A finished review's checkout is removed within a minute of `DONE`, on whichever machine it is.
If that worker is off, the removal waits and retries (backing off up to every 30 minutes) until
the worker answers, as long as `dat serve` runs. Issue and chat runs keep their worktree for 7 days
after `DONE`, then it is removed the same way; rerunning the key makes a fresh one.

The Code review pane always reads on this machine and says what it shows:

- **A PR review** shows the full PR diff at the team's current pass, wherever the run is. When
  that pass was incremental, the label names the commit it started from. While the first pass
  is still being fetched, the pane says "no code yet".
- **An issue run on a worker** shows its last checkpoint fetched back from the worker (the
  `refs/dat/run/<key>` commit in your repository checkout), labelled with that commit. Work the
  team did on the worker after that isn't shown until the next fetch-back.
- **An issue run here** shows its worktree, as before.

When a step needs the run's worker and it doesn't answer (or is draining, or its images are
out of date), the run goes to `WAITING_HOST`. It probes the worker once a minute and carries on from the step it waited in
as soon as the worker answers. After `host_wait` minutes (default 15; set `host_wait: 30` in
`profile.yaml`), the Inbox asks you: **Retry** waits again, **Stop** ends the run and, while
the run has no worktree yet, you can move it to another machine. An invalid run key, a setup
the worker can't run or a worker on another version escalate at once instead of waiting.

`dat move <key> --on <local|worker>` moves a run that has no worktree yet (the run detail and
the Inbox card have the same Move button). `dat serve` applies it between steps: it cancels
the run's job on the old machine and pins the run to the new one. A run that already has work
on its machine stays there, and the refusal shows up as a note on the run.

### Commands

| Command | What it does |
|---|---|
| `dat worker list` | the configured workers |
| `dat worker add <name> --ssh user@host --worker-root ~/dat-worker [--jobs N]` | adds one |
| `dat worker rm <name> [--drop-cleanup]` | removes one (refused while unfinished runs use it, or while finished reviews still have a checkout there to remove; see below) |
| `dat worker check <name>` | connection, handshake and the worker's doctor |
| `dat worker setup <name> [--restart] [--systemd] [--images build\|check] [--json]` | prepares the worker (see above) |
| `dat worker drain <name> [--undo]` | no new runs there; runs already there finish |
| `dat worker status [<name>…] [--json]` | live status, at most 15 s per worker, all at once |

`dat start <KEY> --on desk-pc` runs a ticket there. `dat status` and `dat stack ls` show
each run's and each box's machine. `dat stack ls` lists only your own boxes on a worker,
plus its budget line.

`dat worker rm` (and removing a worker or changing its root in Settings → Workers) is refused
with "pending cleanup(s) of finished reviews" while a finished review's checkout on that worker
hasn't been removed yet. Keep `dat serve` running until the worker answers, then try again. For
a worker that is gone for good, `dat worker rm <name> --drop-cleanup` forgets those cleanups;
their checkouts stay on that machine.

The laptop and its workers need the same dat version: the worker protocol is version 6, and a
worker on another version is refused at the handshake (the run escalates instead of waiting).
After updating dat here, run `dat worker setup <name>` for each worker; it copies this `dat`
and restarts the daemon once no ops run there (see Set it up). Large reviews' inputs and results travel as blobs, which a worker
from before version 2 can't take.

A repository with `setup_host` runs on the laptop only, because `setup_host` uses your own
git and npm credentials.

**Careful with `setup_host` when other people open PRs.** It runs on your machine, outside any
container, with your Git token. In the checkout of a PR, an `npm ci` would also run the install
scripts the PR brings. So a PR review doesn't run it, and says "checks not run" instead
([ADR 0042](adr/0042-reviews-dont-run-host-setup.md)). Two ways to get the checks back: move the
command to `setup`, which runs in a container, or, where you trust everyone who can open a PR,
allow it for that repository in `repos.yaml`:

```yaml
commands:
  setup_host: npm ci --ignore-scripts
  setup_host_in_reviews: true   # false keeps it off and silences the `dat doctor` row
```

A worker with a `command:` instead of `ssh:` works too: setup runs its shell commands
through the part of `command:` before `dat … worker rpc`. That command must never prompt on
the terminal: dat runs it in its own process group, so a password or passphrase prompt stops
it until the timeout. Use non-interactive auth, for example ssh with `-o BatchMode=yes` and a
key in your agent.

### Org tokens (`dat org`)

The hosted relay admits a worker by an org token; `dat org` mints and manages tokens, and
[org](org.md) covers running the service and the data it keeps. A person's token (member kind,
scope `store`, plus `admin` for an org admin) and a worker's token (machine kind, scope `relay`
only) are separate. Tokens come from files or stdin (`-`), never from arguments; a command that
prints a token prints it once.

| Command | What it does |
|---|---|
| `dat org login --url <url> --token-file <f>` | links this install to the org of the token (`dat org login --url https://org.example --token-file alice.token`) |
| `dat org logout [--forget]` | deletes the token; `--forget` also unlinks the org (`dat org logout`) |
| `dat org whoami [--json]` | the org, handle, scopes, expiry and quotas of this install's token (`dat org whoami`) |
| `dat org token create --handle <h> [--admin \| --machine] [--expires YYYY-MM-DD] [--out <f>]` | admin: the first token of a new handle, or a machine token for a worker (`dat org token create --handle desk-pc --machine --out desk.token`) |
| `dat org token self [--expires <d>] [--out <f>]` | another token for your own handle, at most 20 live per handle (`dat org token self --out new.token`) |
| `dat org token recover --handle <h> [--admin] [--expires <d>] [--out <f>]` | admin: a token for a member handle with no live token (`dat org token recover --handle alice --out alice.token`) |
| `dat org token list [--all] [--json]` | the org's live tokens (admin), or your handle's; `--all` adds revoked and expired ones (`dat org token list`) |
| `dat org token revoke <id> [--compromised] [--yes]` | revokes a token; `--compromised` (admin) revokes every live token of its handle after a `y/N` (`dat org token revoke tq4m2x7kd3bne --compromised`, the id from `dat org token list`) |
| `dat org usage [--from <d>] [--to <d>] [--json]` | admin: relay bytes and splices per token per day (`dat org usage`) |
| `dat org audit [--since <d>] [--json]` | admin: token and recovery events (`dat org audit --since 2026-11-01`) |

Rotating your own token: `dat org token self --out new.token`, `dat org login ... --token-file
new.token`, then `dat org token revoke <old id>` (see `token list` for it). A worker's token is
replaced on the worker with `relay token --token-file`. A token with an expiry warns 14 days
ahead in `dat worker status` and Settings, Workers.

## 9. Remote (phone) access

The Android app controls this machine: the inbox, runs and answers. By default the
connection is direct, with no TLS; the app and this machine speak Noise, and only phones you
paired can connect. To reach the machine from anywhere, see "Phone access from anywhere" below.

Say where to listen in `config/local/<profile>/profile.yaml` (never in a team layer; dat
refuses it there). Use an address your phone can reach, such as a Tailscale or LAN IP.
dat never listens on `0.0.0.0` unless you list it.

```yaml
remote:
  listen: ["100.64.0.2:7777"]
```

| Command | What it does |
|---|---|
| `dat remote serve` | serves paired phones on `remote.listen` until stopped |
| `dat remote serve --systemd` | installs and starts a `dat-remote.service` user unit, then returns (`loginctl enable-linger` keeps it after logout) |
| `dat remote pair [--addr ip:port] [--json]` | opens a pairing and prints a QR code and text; scan or paste it in the app within 5 minutes, once |
| `dat remote devices [--json]` | paired phones: name, key fingerprint, paired and last seen |
| `dat remote devices rm <name>` | revokes a phone |

`pair` uses the first non-wildcard `remote.listen` address unless you pass `--addr`. With only a
wildcard address it uses this machine's Tailscale IP on that port when Tailscale is up (a tailnet IP
stays the same wherever the machine is); otherwise pass `--addr` with the IP the phone really uses. The pairing code holds a one-time secret:
don't paste it anywhere you don't trust.

A paired phone gets a shell on this machine.
Treat a phone like an SSH key: if one is lost, run `dat remote devices rm <name>` at once.

### The Android app

Each release has `dev-agent-team-<version>-android-arm64.apk`. Install it on the phone
(allow installs from your browser or file manager), then pair it from the computer with
Settings → Remote → Pair a phone, or `dat remote pair`.

To build it yourself you need the Android SDK in `~/Android/Sdk`, NDK 30.0.16248370
(`sdkmanager "ndk;30.0.16248370"`), the Rust target `aarch64-linux-android` and a JDK 21 with
`javac` (on Fedora, `java-21-openjdk-devel`; the runtime package alone isn't enough):

```
scripts/android-build.sh debug      # a debug APK, ~36 MB
scripts/android-build.sh release    # signed with ~/.config/dat/android/release.jks
adb install -r <the printed APK path>
```

The APK is arm64 only. For the x86_64 emulator, build both ABIs into one APK
(`rustup target add x86_64-linux-android` first):

```
DAT_ANDROID_TARGETS="aarch64 x86_64" scripts/android-build.sh debug   # ~69 MB
```

The emulator reaches the computer's LAN address, so pair it with a code from `dat remote pair`
pasted into the app (`adb shell input text '<code>'`).

`scripts/android-install.sh [debug|release]` does the build and the install in one go: it
installs on every device `adb devices` lists (USB, Wi-Fi debugging, the emulator), or only on
`$ANDROID_SERIAL`, adds the x86_64 ABI when an emulator is connected, and starts the app. It
updates in place, so phones stay paired; when the installed app has another signing key it stops
and says so rather than uninstalling (which would delete the pairing).

#### Signing

Android: releases are signed in CI from the repo secrets `ANDROID_KEYSTORE_B64` (the keystore,
`base64 -w0 release.jks`) and `ANDROID_KEYSTORE_PASSWORD` (store and key password), plus
`ANDROID_KEY_ALIAS` if the key's alias isn't `dat`. The build itself never sees them: CI builds
unsigned (`scripts/android-build.sh unsigned`) and signs with apksigner afterwards. To make CI
refuse a wrong key, set the repo variable `ANDROID_CERT_SHA256` to the certificate's SHA-256
(`keytool -list -v -keystore release.jks`). Keep the keystore safe: an APK signed with another
key can't update the installed app. Without the secrets, a release goes out without the APK.

Worker releases: the `sign` job signs `dat-release.json` (version, protocol, `auto`,
`rollback_to_previous`, the tarball's size and SHA-256) with a password-protected minisign key,
and the `verify` job checks it with the built `dat` before `publish`: the signature, then the
real tarball's size and SHA-256 and an unpack under the updater's rules. Without the secrets the
release fails, since workers can't update to an unsigned release.

- Generate the key once: `minisign -G -p minisign.pub -s minisign.key` (choose a password).
  Store `minisign.key`'s text in the repo secret `DAT_RELEASE_SIGNING_KEY` and the password in
  `DAT_RELEASE_SIGNING_KEY_PASSWORD`. Keep an offline copy of the key and the password.
- Paste `minisign.pub`'s second line (the base64 key) into `crates/dat/src/update/keys.rs`
  `CURRENT` before the first release that ships self-update. The tree ships a placeholder that
  trusts nothing, so a release cut before that fails in CI.
- Rotation. A worker checks a new release with the keys compiled into the release it runs, not
  the new one, so a release must be signed by a key the release before it already ships:
  1. Generate the new key pair as above, with an offline copy.
  2. Release N: set `NEXT` to the new public key, keep `CURRENT`. N is still signed with the
     old key (the secrets don't change yet).
  3. After N is published, replace both secrets, `DAT_RELEASE_SIGNING_KEY` and
     `DAT_RELEASE_SIGNING_KEY_PASSWORD`, with the new key's.
  4. Release N+1: signed with the new key, which workers on N trust. It still ships both keys.
  5. Release N+2 or later: `CURRENT` = the new key, `NEXT = None`.
  6. Keep the offline copies of both keys until no worker runs a release older than N.

  Never paste a new key straight into `CURRENT`, and never sign with a key in the same
  release that first ships it: every deployed worker would refuse the release. CI's `verify`
  job checks this (`scripts/release-key-check.sh`): the signing key must be `CURRENT` or
  `NEXT` in the `keys.rs` of the last published release, or the release fails. Only a
  deliberate break (the old key lost or compromised) sets the repo variable
  `DAT_ALLOW_KEY_BREAK=1` for that release (and removes it after), and every worker then
  installs it by hand. A worker that skipped N also reports N+1 as "install by hand".
- `release/policy.json` maps a version to a reason in `not_auto` (workers don't take it
  unprompted) and `no_rollback` (no rolling back past it). Use them for a release that changes
  an on-disk format (spec §9.4, "Data compatibility"). The keys must be bare versions
  (`0.3.0`, not `v0.3.0`); CI reads the file with the updater's own parser and fails on a typo.

Terminals survive `systemctl --user restart dat-remote`: the unit stops only the server, not
the tmux sessions it started.

A terminal whose command starts with `claude` or `codex` runs the agent in the agent container
(with a dat subscription and the implementer's egress allowlist), not on this machine. It opens
only in a dat worktree or in a folder you grant it, in `config/local/<profile>/profile.yaml`:

```yaml
remote:
  agent_terminal_dirs:
    - ~/src/my-app
```

A grant gives the agent read and write access to that folder and everything below it, `.env`
files and `.git` included; it does not change where jobs work (`source:` does). The container
gets the whole worktree or grant (the outermost, if grants nest) at `/work` and starts in the
folder you opened. Grant project folders: the dat root and any folder holding it, your home
folder or above, a grant holding a credential folder, and credential folders such as `~/.ssh`,
`~/.config` or `~/.local/share` are refused either way, as are dat's own clones and the worktree
collections under `data/worktrees`. A repo `source:` checkout outside the dat root counts as
granted; a relative `source:`, which lies under the dat root (the e2e sandbox's), does not take
agent terminals. An entry that is not absolute or `~/...`, or has a `.` or `..` part, is skipped
with a warning. A grant listed by a path inside another grant is ignored (an agent working in the
outer one could make that path a symlink to anywhere): grant it by its own path. A grant
outside your home folder takes effect after `dat remote serve` restarts. A refused folder is an
error when you open the terminal.

### Phone access from anywhere (relay)

`dat-relay` is a small server you run on a VPS. It forwards the encrypted traffic between
your phone and this machine and nothing else: it can't read it or pretend to be either side.
It does receive the host secret (that is how this machine owns its room).

Run it behind a TLS reverse proxy; `docs/relay.md` has the flags, a systemd unit and Caddy
and nginx configs. Then tell the host about it:

```
dat remote relay init wss://relay.example
dat remote relay show
```

`init` makes the host secret and keeps it in `config/local/<profile>/profile.yaml` (mode
0600); `show` prints the relay URL and room, and the `--allow-room <room>` to add on the relay
(do: without an allow-list anyone's host can use your relay). Restart `dat remote serve`
(`systemctl --user restart dat-remote` when it runs as the service) to dial the relay. Use one
secret per host: two hosts with the same secret take turns on the room.

A phone learns the relay from its pairing code, so re-pair existing phones: run
`dat remote pair` again and scan the new code. The app tries the direct address first and
then the relay; it shows "via relay" when it uses the relay.

- The host secret lives only in `config/local` (0600). Don't share or commit it.
- The room id only lets someone queue as a phone, which the Noise handshake then rejects. A
  relay or someone squatting on it can at most deny service.
- A refusal shown through a relay ("pair again") could come from a broken or hostile relay.
  Re-pair only with a code from your own host.
- If the room leaks or a revoked phone misbehaves, run `dat remote relay init --force <url>`,
  update the relay's `--allow-room`, restart (`systemctl --user restart dat-remote`) and
  re-pair every phone: the old room stops working.

## 10. MCP servers

Roles can query MCP servers (logs, metrics) through the `dat-mcp` gateway. Build
its image once: `docker build -f images/mcp/Dockerfile -t dat/mcp .`

**Configure** servers in `profiles/<p>/mcp.yaml`; override it in
`config/local/<p>/mcp.yaml` (`profiles/e2e/mcp.yaml` is a working example):

```yaml
servers:
  loki:
    url: https://loki-mcp.example.com/mcp
    auth: { bearer: MCP_LOKI_TOKEN }     # or { oauth: { scopes: [...] } }
    max_result_bytes: 65536              # per result, default 64 KiB
    timeout_secs: 50
    tools:
      loki_query:
        read_only: true                  # you assert it when the server has no readOnlyHint
        deny_args: [url, token, password]
        limits:
          args: { limit: { max: 500, default: 100 } }
          time_range: { start: start, end: end, unit: rfc3339, max: 6h, default: 1h }
prefetch:
  log_snapshot:
    - { as: errors_last_hour, server: loki, tool: loki_query,
        args: { query: '{env="prod"} |= "level=error"', start: "-1h", end: "now", limit: 100 } }
```

Other server keys: `headers`, `ca_file` (a PEM CA for LAN upstreams; a relative path
is looked up in `config/local/<p>/`, then `profiles/<p>/`; an absolute path is used as is;
dat copies it to `data/mcp/etc/<server>.ca.pem`). `timeout_secs` must stay below 60 (the
Claude CLI gives up on a tool call after ~60 s). A tool is read-only or has `write: true`.
Relative prefetch times are resolved by dat.

**Secrets**: bearer tokens go in `.env` under the key named in `auth.bearer`
(e.g. `MCP_LOKI_TOKEN=...`). Only the gateway reads them, never agents.

**Give a role access** in `agents.yaml`:

```yaml
log_checker:
  mcp: ["loki:loki_query", "loki:*"]   # "server:tool" or "server:*"
  prefetch: log_snapshot               # a set from mcp.yaml
  mcp_max_calls: 30                    # default 30
```

Or **per repository** in `repos.yaml` (`mcp: ["my-server:*"]`): every agent of a run on that repo
gets those tools, workflow packages included.

**OAuth servers**: `dat mcp login <server>` lists the origins it will contact
(confirm, or pass `--yes-origins a,b`), opens your browser and catches the login
on a local 127.0.0.1 callback. Chat → **MCP servers** (header) has a **Log in** button.

**Status**: `dat mcp status [--json]` shows each server as `ok`, `down: <reason>`
or `needs_login`, and whether a restart is pending. It never starts the gateway:
before the first MCP job (or with the gateway stopped) servers show
`down: gateway not running`; without servers it prints `no MCP servers configured`. `dat doctor` adds rows for the
image (`dat/mcp`), the MCP config, and the OAuth login state per server.

**Inbox**: an "MCP server <name> unavailable" (`mcp_down`) or "Re-authorize <name>" (`mcp_login`) item (one per server) appears when a job's
server is unhealthy. In v1 that job escalates instead of waiting. The item closes
by itself once the server is healthy again.

**Workers**: roles with MCP run on LAN workers too, and the gateway, its grants, tools, credentials, OAuth logins and audit stay on this machine. Prefetch runs here, and its results travel in the job's input. Live calls go from the agent on the worker to a small forwarder there (`dat-mcp-fwd-<id>`, image `dat/mcp`), over the worker's existing ssh connection, to this machine's gateway on `127.0.0.1:8782`. This machine opens no port on your network.

- **Grants:** each job's grant starts counting when the job starts, not while it waits, and ends with it.
- **Lost connections:** if the connection drops during a call, the agent is told the call's outcome is unknown. dat never repeats an MCP call.
- **Limits:** at most 4 calls run at once per job.
- **Setup:** `dat worker setup <name>` builds `dat/mcp` on the worker. `dat worker check <name>` probes MCP from the worker to here.
- **One machine, two roles:** if this machine is also a worker's Docker (a loopback worker), `dat worker setup` retags `dat/mcp` there, so the local gateway is recreated once no MCP job runs; a source `docker build -t dat/mcp` marks the worker's image stale.
- **Port 8782:** a gateway started by an older dat lacks this port. It is recreated once no MCP job runs; until then, worker calls fail with "not made".

**Audit and files**: all under `data/mcp/`: `etc/` (generated config), `grants/`,
`oauth/` (tokens) and `audit/<job>.jsonl` (one line per call).

**One gateway per machine**: there is a single `dat-mcp` container (host port
127.0.0.1:8781 for this machine's control calls; 127.0.0.1:8782 only for calls from
agents on workers, which this laptop's relay forwards; local agents use `dat-mcp:8080`
on the Docker network), configured from
the `data/mcp/` of whichever checkout started it.
A second checkout on the same machine has its own host token, so its `/reload`
gets HTTP 401 and its MCP jobs fail; its worker calls are refused the same way,
since their grants go to its own `data/mcp/grants`. Run MCP roles from one checkout only.
`scripts/mcp-e2e.sh` in full mode rewrites the live gateway's config (`etc/`) the
same way, so run it only from the checkout that owns the gateway.

**Known limits**: loki-mcp v0.6.0 cannot run metric queries, so prefetch is capped
raw log lines. A prebuilt image (deb/rpm installs, and what `dat worker setup`
builds on a worker) runs this laptop's binary on Debian bookworm (glibc 2.36). Release
builds ship static (musl) dat-mcp and dat-proxy. In a checkout, `scripts/build-static.sh`
builds them into `target/static/` (in `rust:1-alpine`, needs Docker); setup takes the newer
of those and the ones beside dat, and refuses a binary that needs a newer glibc than 2.36
(one built on the host of a current distro). Fixture data ages; re-seed with
`scripts/loki-fixture.sh seed`. Testing: `scripts/loki-fixture.sh`,
`scripts/mcp-gateway-probe.sh`, `scripts/mcp-e2e.sh`, and the manual checklist
`scripts/mcp-acceptance.md`.

## 11. Troubleshooting

| Symptom | Fix |
|---|---|
| Anything | `dat doctor` first |
| App says "has `dat serve` run yet?" | Start `dat serve` once; it creates `data/state.db` |
| `repository checkout is missing` | Local repo (`vcs: local`) without its folder. Hosted repos clone automatically |
| `could not clone …` | No token and no SSH key for that host: add a token in Settings → Secrets |
| `… has no user.name or user.email for commits` | dat's clone (or your checkout) has no git identity: run the `git -C <path> config` the message shows, or `git config --global user.name/user.email`. Workers take it from this machine |
| `Jira not connected` | `acli jira auth login --web`, or set JIRA_EMAIL + JIRA_TOKEN |
| `PR provider returned 401/403` | Token lacks access to that repository; check its scopes |
| Run stuck in WAITING_QUOTA | The run says which: "waiting for quota" resumes when quota returns, or add a subscription; "no Claude login is connected" or "the saved Claude login was refused" needs a login in Settings → Subscriptions |
| Settings changes not picked up | `dat serve` reloads after the current steps finish |

Logs: `dat serve` prints to its terminal. Agent transcripts are in
`data/jobs/<job>/stream.jsonl`. All state is in `data/state.db` (SQLite).
