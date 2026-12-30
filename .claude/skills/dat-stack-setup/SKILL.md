---
name: dat-stack-setup
description: Use when setting up a docker compose project to run in dat boxes, turning on the agent box shell (`agent_shell`, `dat-box`) for a repository, adding box-only secret files, or preparing a LAN worker for such a repository; also when a box gate hangs, agents return blocked for a missing runtime, or `dat doctor` flags a stack repo.
---

# Setting up a dat stack repository

## Overview
A stack repository runs its gates, and optionally its agents' shell commands, in a Sysbox box
holding the project's compose stack. The steps are in docs/MANUAL.md §7 ("Setting up a compose
project", "Agent shell") and §8 (LAN workers); follow them in this order. This skill adds what
those steps don't catch.

## Order
1. Get the project running by hand on the machine, as its README says.
2. Write the repo block from the template `docs/stacks/example.yaml`. Apply it with
   `scripts/setup-stack.sh <repo> <block.yaml> <checkout>`, which merges into
   `config/local/<profile>/repos.yaml` and prints the sudo commands for a missing `nosuid,nodev`
   worktrees mount. Ask before changing the config of a dat app that's running.
3. Prove one gate by hand: `dat stack gate <repo> test --worktree <dir>`, then `dat stack down <key>`.
4. Only then set `agent_shell: true`. The roles that get the shell need the Bash tool and a
   non-empty `egress` (MANUAL §7 "Agent shell").
5. Prove the shell with one real run. Word the ticket as a small code task whose acceptance
   criteria list the `dat-box` commands (see the dat-sandbox-e2e skill, Gotchas), run it with
   `--model haiku`, and read the `box_exec` events and the implementer's transcript.
6. Worker: `dat worker add`, `dat worker check <name>`, `dat worker setup <name>` (MANUAL §8),
   then the same one-ticket run with `dat start <KEY> --on <name>`.

## Repo block checks the template doesn't enforce
| Check | Why |
|---|---|
| `test` waits for whatever the app container installs on start (deps, migrations, db up) | the first gate on a fresh box runs while the stack is still starting |
| Wait loops never contain the text they `pgrep -f` for: `pgrep -f "composer[ ]install"`, and no "composer install" in the error message | `pgrep -f` sees the gate's own shell; the gate waits its full cap and fails |
| No `cmd \| head` in commands whose exit matters | the pipe returns `head`'s exit |
| Secrets agents shouldn't hold go in a `files:` entry `{path, from}`: `from` is a 0600/0400 file outside the checkout, holding a read-only or scoped token | agents read the worktree; redaction covers only `dat-box` and gate output |
| The app's log and debug output stays out of the worktree, or debug is off (Tracy `backend/log`, Laravel `storage/logs` with `APP_DEBUG`) | error pages dump the environment where agents can Read it |
| `network: open` only when tools ignore `HTTPS_PROXY` | open boxes bypass the egress allowlist |
| `layout` matches where the tests are: directories (`{src: src, tests: tests}`) or tests beside the code (`{src: '.', tests: '**/*_test.go'}`, MANUAL §3) | with the wrong layout a role's changes are put back after every job |
| With a glob layout, check whether the tests need fixtures that don't match the glob (`testdata/`, a config file `init()` reads, like prebid-server's `pbs.local.yml`) | the test author can't write them; the manager must give them to the implementer, and a fixture that `.gitignore` covers needs a negation the implementer adds |

## Peer repos
A ticket can run another repo's stack next to the primary's in the same box (chosen by the refiner, `dat start --peer <repo>` / `--no-peers`, a `peers:` answer, or the app start dialog). A plan chunk may also name a peer `repo`: approving the plan makes that peer writable (own run branch, MR, state), see below. Peers, read-only and writable, run on workers too (wire protocol 6; a worker on protocol 4 shows as incompatible until `dat worker setup` updates it). To serve as a peer, a repo needs nothing beyond a working `stack:` block with `compose`:
- Peer worktrees live under `data/worktrees/peers/<repo>/<key>`, inside the existing `data/worktrees` mount: no second mount, nothing to set up.
- `prepare` must write cache dirs under `$DAT_CACHE` (`"${DAT_CACHE:-/var/lib/docker/dat-cache}/<svc>/$i"`), not a hard-coded path: a peer's cache root is `dat-cache/<repo>`. See `docs/stacks/prebid-server.yaml`.
- The repo name must be a valid compose project name (lowercase letters, digits, `-`, `_`): it becomes `docker compose -p <repo>`.
- A peer's `memory` and `cpus` add to the box, so check `boxes.memory_budget` can hold the sum.
- After changing `images/agent-base`, rebuild it: agents reach a peer with `dat-box --repo <peer>`, and `dat-box` sends its cwd so a command runs in the right checkout (`/work`, `/peers/<repo>`). An old serve ignores `--repo` and runs in the primary.
- Writable peers: the repo needs a `vcs` entry and a push target like any repo. The plan card shows `MRs in: <repo>, … · running only: …`; answer `readonly: <repo>` to keep one read-only, or start with `--peer <repo>:rw` to pre-mark it. One MR per repo with commits, bodies carry `Related MRs`, `Merge order`, `Tested with`; CI waits for every MR; one tracker comment lists them. Light (single-agent) packages and `existing_pr` runs refuse writable peers.

## Machine and worker checks
- After changing `images/agent-base`, run `dat worker setup` on each worker. Package agents
  (opus-light, team) always use `dat/agent-base`, and an old image has no `dat-box`.
- Laptop and workers run the same dat build: older workers can't run newer git ops.
- One dat root per Docker host owns `dat-proxy`; other roots link `data/proxy` to it.

## Common mistakes
- Turning on `agent_shell` before a hand gate passes: every failure then looks like a shell bug.
- Calling the setup done when `dat doctor` passes: doctor checks config, not that a box starts.
- Judging a call by its `box_exec` exit code alone: read the transcript (`cmd | head`, wrong paths).
