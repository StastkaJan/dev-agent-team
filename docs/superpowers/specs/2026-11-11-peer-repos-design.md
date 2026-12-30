# Peer repos: several repos' stacks in one run's box

Status: design, 2026-11-11. Builds on [stack boxes](2026-10-26-stack-boxes-design.md) and
[agent box shell](2026-10-29-agent-box-shell-design.md). Reviewed adversarially twice (Claude
subagent on the approach; a second Claude on this spec against the code).

## 1. Why

Some features span repos that talk to each other at runtime. "Automatic keys" changes atlas (PHP,
enqueues jobs) and browser-runner (Node + Chrome, consumes them). On the laptop both compose
projects share one Docker and the external `intranet` network; puppeteer reaches atlas's RabbitMQ
as `atlas-rabbit` (`RABBIT_HOSTS` in its `.env.defaults`). adtrack joins the same network with
fixed `172.21.4.x` addresses after `up` (`docker.sh`); atlas uses `172.21.7.x`.

In dat today a run has one repo (`Ctx.repo`, flow.rs) and one box, and boxes cannot reach each
other (`BLOCKED`, stack.rs). So an atlas run cannot test against a running browser-runner, and
one ticket cannot produce MRs in two repos.

## 2. The whole effort, and where this spec sits

1. **browser-runner stack.** A `stack:` block for browser-runner: headless Chrome (no X11
   mount, no `DISPLAY`), egress for the outside APIs it calls. Config work (`dat-stack-setup`).
2. **Peer repos (this spec).** A run brings other repos' stacks up beside its own, in its own
   box, on this machine. Only the primary repo is changed and gets an MR.
3. **Writable peers.** Each repo of the run gets a worktree, branch, gates and MR; plan chunks
   name their repo; MRs cross-reference each other.

Later, each its own spec: peers on workers (§11), a post-`up` hook (adtrack), shared-service
dedupe (§12).

### Rejected: linked boxes

One box per repo, joined by a host "link network". Rejected after an adversarial review:

- Two runs' boxes live on different clocks. A box exists only in `Planning | Chunks |
  CodeReview | Verify` (`needs_box`, flow.rs:362); when the peer run is escalated or waiting,
  the primary's gate fails with "connection refused" and the implementer "fixes" the primary.
- The run host is chosen per repo (`Profile::default_host`); two runs can land on two
  machines, and a Docker bridge doesn't span machines.
- Admission takes one box at a time; two pairs can each hold one box and wait forever.
- The box firewall forbids reaching other containers on purpose; a link network is a
  cross-run hole, and inner published ports bind every box interface.
- Peer IP changes on box restart; no Docker DNS in boxes; fixed `172.21/16` inner subnets
  collide with host-assigned bridges; the reaper either reaps or leaks link networks.

One box per run with several checkouts has none of these: one inner Docker, one `intranet`,
one admission, one lifecycle, one trust domain (the ticket).

Out of scope for the whole effort: repos of one run on different machines.

## 3. Goals, non-goals

Goals:
- A run can have peers: other configured repos with a compose `stack:`, brought up in the
  run's box next to the primary's stack, sharing its inner Docker and networks.
- Peers are chosen per ticket (refiner, overridable), never fixed per repo in config.
- A peer follows its branch: refreshed between chunks, never in the middle of one.
- Every gate result and the MR record the peer commits they ran against, and those records
  are true (§6.5).
- Peer failures are reported as peer failures, never as the primary's code failures.
- Peer secrets are redacted like the primary's.
- Single-repo runs behave as today; every shared code path changed here is tested on the
  single-repo path too.

Non-goals (this spec):
- Changing peers; peer gates; peer MRs (step 3).
- Runs with peers on a worker (§11). `--on <worker>` with peers is refused with a clear
  message; a profile whose `run_on` sends the primary to a worker runs a peered run here.
- Peers that join networks after `up` (adtrack). Needs a post-`up` hook; later.
- Changing the peer set after the run started. The start flag and plan review cover a wrong
  refiner pick.
- Shared-service dedupe (§12).

## 4. Run model

`Ctx` gains `peers: Vec<Peer>`, `Peer { repo, r#ref, sha: Option<String> }`:
- `ref`: a branch of the peer. Default: the peer repo's `base`, or its default branch when
  `base` is empty.
- `sha`: the commit the box runs now; set at checkout, updated at each refresh (§6.5).

The full per-repo shape (branch, worktree, base, PR per repo) is step 3's `Ctx` refactor; the
box layer is generalized now (§6.1) so step 3 doesn't redo it.

Choosing peers:
- The refiner returns `peers: [{repo, ref?}]` next to `repo`, choosing from configured repos
  with a compose `stack:` other than `repo`. `prompts/refiner.md` and its schema gain the
  field; empty when the ticket doesn't need another repo running.
- `dat start <KEY> --peer <repo>[@<branch>]` (repeatable) overrides the refiner's choice;
  `--no-peers` clears it. The app's start dialog gets the same field.
- A run with peers is a "big ticket": it pauses in plan review, which shows the peers and
  lets the user change them before any box exists.
- Validation at triage/start: each peer is a configured repo with a compose `stack:`, isn't
  the primary, appears once; the primary has a compose `stack:` too (a `dockerfile:` stack
  has no compose project to share networks with).

## 5. Host

Peered runs run on this machine (§3). Host selection: a run with peers and `--on <worker>`
is refused at start; a peered run whose profile default is a worker stays local, and the
start reports why. Each peer's managed clone is fetched here like the primary's.

## 6. Box

### 6.1 Checkouts: a list, primary first

The box layer gets a list of checkouts instead of one worktree:

```rust
struct Checkout { repo: String, wt: PathBuf, mount: String, project: Option<String>, stack: Stack }
// [0] = primary: mount "/work", project None (compose's default, unchanged)
// [i] = peer:    mount "/peers/<repo>", project Some("<repo>")
```

Everything that hard-codes `/work` or the primary's compose file takes a `Checkout`:
`box_run_args` (mounts, `files:`), `in_box` (working directory), `compose_in_box`,
`exec_args`, `kill_args`, `restart_args`, `sweep_script`, `owner_check_script`,
`SETUID_CHECK`, teardown's mount inspection and worktree checks (`host_dirty`,
`remove_placeholders`, the fixer container), `start_stopped`, and
`boxshell::compose_services`. With one checkout these produce today's arguments exactly;
tests pin that.

Peer worktree: a detached worktree of the peer's managed clone at
`data/worktrees/peers/<repo>/<key>`. The leaf is the run key (the agent freeze finds the box
from `wt.file_name()`, runner.rs:720) and the location must pass `mount_ok`; step 3 relies on
both. It is box-writable and never committed or pushed; teardown removes it with the same
checks as the main worktree.

Peer `files:` mount `:ro` at `/peers/<repo>/<rel>`. `check_branch_ignores` runs against each
peer worktree.

### 6.2 Secrets

`box_secrets` and the `mounted.json` list (stack.rs:872, 1457) cover every checkout's
`files:`, so peer env values are redacted in setup and gate output like the primary's.

### 6.3 Setup order

After dockerd, uplink and reset, `setup_box` runs each phase over all checkouts, primary
first, then each peer in `peers` order:

1. preload: each checkout's `preload_images`, into the run's cache volume;
2. build: `compose [-p <project>] -f <compose> -f /dat/override-<repo>.yml build`, always
   (the layer cache makes an unchanged build cheap);
3. prepare: every checkout's `prepare`, in its mount;
4. up: every checkout's `compose up -d`.

All `prepare`s run before any `up`, so it doesn't matter which repo creates a shared network
(atlas's prepare creates `intranet`; with browser-runner as primary and atlas as peer, puppeteer's
`up` still finds it).

Per checkout:
- `/dat/override-<repo>.yml` from `override_yaml` (tmpfs masks, proxy env, build network,
  cache mounts). The primary keeps `/dat/override.yml`.
- Cache dirs: primary `dat-cache/<svc>/<i>` (unchanged); peers `dat-cache/<repo>/<svc>/<i>`.
  `prepare` gets `DAT_CACHE=<that repo's cache root>`, so a prepare that creates cache dirs
  works as primary and as peer once it uses `$DAT_CACHE` (bid-server's prepare hard-codes
  the path today and is updated in the same change).
- A failing peer step (preload, build, prepare, up) is a box failure naming the peer
  ("peer browser-runner: compose up failed: …"), never a `branch_caused` step of the
  primary. A port clash between projects surfaces as compose's own "port is already
  allocated", tagged with the peer's name.

### 6.4 Resources, network, admission

- Box memory = primary `memory` + each peer's `memory`; cpus likewise. Admission uses the sum
  and admits one box.
- Admission, the per-repo box cap (`max_boxes`) and the cache volume are the primary's. Peer
  images live in the primary's cache volumes; a peer's own `max_boxes` doesn't apply.
- Network mode is the primary's. In `proxy` mode the egress allowlist is the union of all
  repos' `egress`. `NO_PROXY` (overrides and the one `docker-config.json`) is built once from
  every project's service names, network aliases and `container_name`s, since projects reach
  each other by alias (`atlas-rabbit`, `browser-runner`).

### 6.5 Following the peer branch

Refresh points (as built, plan D2): the start of each chunk, before its first gate; the start of
each light-path round; the start of self-review (code review agents can use the box shell); and
the rebase just before its Green gate, the run's pre-PR verification (VERIFY itself runs no gate).
At each one, for each read-only peer (a writable peer is on its run branch and never refreshed):
1. fetch `ref`;
2. if it moved, or the peer worktree isn't clean (`git status --porcelain`; box services or
   the shell may have changed tracked files):
   - `compose -p <repo> stop`;
   - sweep `/peers/<repo>` in the box (ownership back to the user; the box writes as root);
   - `git checkout --force --detach <sha>` and `git clean -fd` (ignored files like
     `node_modules` stay);
   - `compose -p <repo> build` and `compose -p <repo> up -d --force-recreate` (source is
     bind-mounted, so plain `up -d` would keep running the old code);
   - set `sha`; emit `peer_updated {repo, from, to}`.

Never in the middle of a chunk: all test/implement/fix rounds of one chunk see one peer
commit. A fetch error keeps the current commit and logs it. A `ref` that's gone at the first
checkout escalates and asks for another branch.

### 6.6 State, reuse, stop/start

- Peers `{repo, sha, worktree}` are recorded in the box `State` (`state.json`), which
  teardown reads after the container is gone; `mounted.json` gains the peers' file paths for
  redaction.
- `reuse_decision` reuses a running box only if its peer set (repos and worktrees) matches;
  a moved `sha` is handled by refresh, not by a rebuild.
- `start_stopped` (after the box shell's `stop_box`) brings up every checkout's project, in
  setup order.
- One box, one box network, one cache volume per run: reaper and admission lock unchanged.

## 7. Agents and the box shell

- Agents need no new mount: every configured repo is already mounted read-only at
  `/refs/<repo>` (runner.rs:187). The prompt context lists each peer's `ref` and `sha`, so an
  agent reads the peer's code with `git -C /refs/<repo> show <sha>:<path>`.
- `dat-box --repo <name>` runs in that checkout's project (`--service` names a service of it);
  kill and restart on timeout go to the same project.

## 8. Gates and failures

- Gates are the primary's `commands`, in the primary's service. With peers up, the primary's
  tests that talk to them are the integration test.
- Every gate result carries `peers: {<repo>: <sha>}`.
- Before each gate, dat looks at each peer project's containers. A service that is
  restarting, or exited non-zero, counts as down (a one-shot service that exited 0 is fine).
  Down: `compose -p <repo> up -d` once; still down → box failure "peer <repo>: <service> is
  down", which escalates. It never reaches the implementer.
- A gate failure after a peer moved since the last green gate starts with
  "<repo> moved <from>→<to> since the last green gate".

## 9. MR and tracker

The MR description gets a "Tested with" section: `<repo> @ <ref> (<sha>)` per peer, from the
last green gate. The tracker comment announcing the ready MR repeats it.

## 10. Testing

Unit (pure functions):
- Every function from §6.1 with one checkout returns today's arguments (pinned).
- Same functions with a peer: mounts, `files:`, working dirs, `-p`, override names, cache
  paths, `DAT_CACHE`.
- Secrets list covers peer files.
- Summed memory/cpus; `NO_PROXY` from services, aliases and container names of all projects.
- `reuse_decision` with peers (same set → reuse; added/removed → rebuild; moved sha → reuse).
- Health check: restarting / exited non-zero = down; exited 0 = fine.
- Refiner output, `--peer` / `--no-peers` parsing and validation; `--on` with peers refused.

Flow:
- `peers` persists in `Ctx`; old run records without it load as single-repo.
- A peer move between chunks refreshes; a move mid-chunk doesn't; a dirty peer worktree is
  reset at the next refresh point.
- Peer setup and down failures escalate as box failures, never reach the implementer.
- `start_stopped` brings every project back.

E2E (`dat-sandbox-e2e`): two small local stack repos; the primary's test calls the peer's
service over a network the peer's prepare creates (so the order rule of §6.3 is covered).
Green with the peer; a peer whose compose up fails escalates naming the peer, and the
implementer isn't called. One single-repo run checks nothing changed.

Acceptance (after step 1): an atlas run with browser-runner as peer; a codecept test, or a
manual `dat-box` check, enqueues an automatic-keys job and sees puppeteer consume it.

## 11. Later: peers on workers

Designed in [writable peers §7](2026-11-11-writable-peers-design.md#7-the-whole-box-on-a-worker-d5)
(2026-11-12), for read-only and writable peers. The notes below are what that design starts from.

Workers don't hold repos; the laptop ships code (`sync_code`), `files:` (one staging dir per
key, rels under `/work`) and host images per run. Peers there need: syncing each peer's sha,
an executor op that makes and moves the peer worktree, per-checkout `files:` staging, peer
host-built images, peer repo config in the job, and `check_remote_repo` per peer. Its own
spec once local peers are proven.

## 12. Later: shared services

When several repos would each start the same kind of service (RabbitMQ, Redis, a database),
the box should run it once. A peer's `stack:` could say `shared: {rabbit: atlas-rabbit}`: dat
scales the peer's `rabbit` to zero in its override and adds the alias `rabbit` for
`atlas-rabbit` on their shared network. browser-runner has no broker of its own; adtrack (own
rabbit, mariadb, redis, keydb, four ClickHouse servers) is the case that needs it, together
with the post-`up` hook.
