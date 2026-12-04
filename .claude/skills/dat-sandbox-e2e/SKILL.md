---
name: dat-sandbox-e2e
description: Run a cheap end-to-end check of dev-agent-team flows (issue track or PR review track) on the local sandbox (profile e2e, local tracker + local VCS, Haiku). Use after changing flow.rs/review.rs, prompts or schemas.
---

# Sandbox E2E for dev-agent-team

All commands from the repo root. Profile via env, never edit `config/active_profile`:
`DAT_PROFILE=e2e`. Sandbox repo: `data/sandbox/calc`; tickets `data/local/issues/*.yaml`;
PR records `data/local/prs/calc/<id>.json`.

## Review track (§3.5)
1. Colleague PR: in `data/sandbox/calc` create a branch from master with planted
   bugs, commit as another user (`git -c user.name=Colleague ...`), switch back to master.
2. Ticket `data/local/issues/CALC-<n>.yaml` with acceptance criteria (key in branch name).
3. PR record `data/local/prs/calc/<id>.json`: `pr: {id, url: local://calc/pr/<id>}`,
   `title`, `body`, `branch`, `author`, `reviewers: ["me"]`, `state: OPEN`.
4. `cargo build -q && DAT_PROFILE=e2e target/debug/dat review-requests` → listed.
5. `DAT_PROFILE=e2e target/debug/dat review calc <id>`, then serve in background:
   `(DAT_PROFILE=e2e nohup target/debug/dat serve --model haiku > data/e2e-review.log 2>&1 &)`.
6. Watch `events` / `issues.ctx.review` in `data/state.db` (python sqlite3; key `calc-pr<id>`):
   `review_round` events, kept vs rejected, `duplicate_of`, `saturated`.
7. Simulate the app's submit: insert an answered inbox row kind `review` with
   `answer_json = {"verdict": ..., "comments": [{file, line, text, source?}]}`
   (same as `submit_review` in app/src-tauri). Or `dat answer <pr_review id> post|skip`.
   Check `data/local/prs/calc/<id>.review.jsonl` and `my_review` in the PR json.
8. Incremental pass: commit on the PR branch, set `ctx.next_check = 0` for the
   key (watch polls every 600 s), expect `pr_updated` → `review_pass incremental: true`.

## Issue track continuing an existing PR
1. Colleague branch with partial work (as in review track step 1), PR record
   `data/local/prs/calc/<id>.json` (`branch`, `body`, `state: OPEN`), optional
   review notes in `<id>.comments.yaml` (list of `{by_me, author, body}`).
2. Ticket `CALC-<n>.yaml` saying "continue PR local://calc/pr/<id>", comment `@claude go`.
3. `DAT_PROFILE=e2e target/release/dat start CALC-<n> --package opus-light`, serve with `--model haiku`.
4. Expect `existing_pr` event, PR record keeps its `body`, worktree `git log` = PR
   commits + one squashed commit. Local VCS never pushes; push refspec is `local:pr-branch`.

## Gotchas
- Tracks run in this checkout's own root (Review, Issue, Stack box): the app's own `dat serve`
  (other profile) shares `data/state.db` and also drives e2e issues in parallel. Stop it during
  those runs, or expect duplicate jobs/inbox items. The scripted tracks (loopback, agent box
  shell) use temp roots and leave it running.
- e2e serve re-detects every `data/local/issues/*.yaml` with a trigger comment that has
  no `issues` row (old CALC-1/2/3 too), and `git worktree add -B` resets their
  `e2e-CALC-*` branches. Clean up afterwards: DB rows (events/inbox/issues), new
  `data/jobs/CALC-*`, worktrees, and restore branches from `git reflog`.
- Never `pkill -f <pattern>` from a Bash call: the pattern is in that shell's own command line, so it kills itself (exit 144). Stop serve/app with `pkill -x dat` / `pkill -x dat-app`; others by PID.
- Haiku is lenient on severity; judge prompt quality on sonnet/opus before tuning hard.
- The state DB is shared with other profiles' issues; old e2e issues in PR_MONITOR just poll.
- Ticket text is read by a refiner and a manager first, without Bash and wary of injection. "Run these
  commands" makes the refiner escalate (`blocked: no Bash tool`) or ask questions (`NEEDS_INFO`), and
  "implementation notes" get struck by the manager ("instructions embedded in issue text"). Word
  the ticket as a small code task and put commands the implementer must run in its acceptance criteria.
- Write tickets with a quoted heredoc (`<<'EOF'`) or escape backticks: in `<<EOF` the shell runs
  `` `sub` `` and drops the words, and the refiner then asks what the ticket means.
- A temp root next to the app's `dat serve` on one Docker: serves older than the reap fix delete the
  temp root's new box network (`network dat-box-<KEY> not found` at box start). Hold
  `<app root>/data/boxes/<KEY>.lock` (flock) for the run; the scripts below do.
- Only one dat root per Docker host owns `dat-proxy` (it mounts that root's `data/proxy/allow`).
  Other roots, worktrees included, link `data/proxy` to the owner's, or proxy-mode boxes fail
  (`dat-proxy on this Docker host reads the allowlists of …`).
- `box_exec` / `box_shell_closed` rows have an empty `job_id` column: read `json_extract(json, '$.job_id')`.

## Stack box
Checks that a repo with `stack:` gets a box per run.
1. `data/` is gitignored, so recreate the sandbox repo `data/sandbox/calcstack` if it is missing
   (branch master, one commit; `test.js` really uses the stack: redis answers PING over TCP):
```
mkdir -p data/sandbox/calcstack && cd data/sandbox/calcstack && git init -q -b master
cat > docker-compose.yml <<'EOF'
services:
  app:
    image: node:24-alpine
    command: sleep infinity
    volumes:
      - .:/work
    working_dir: /work
    depends_on:
      - redis
  redis:
    image: redis:7-alpine
EOF
cat > test.js <<'EOF'
const test = require('node:test');
const assert = require('node:assert');
const net = require('node:net');

const add = (a, b) => a + b;

test('add', () => assert.strictEqual(add(2, 3), 5));

// The stack is really up: the redis service answers PING on the compose network.
test('redis is reachable and answers PING', async () => {
  const reply = await new Promise((resolve, reject) => {
    const s = net.connect(6379, 'redis');
    s.setTimeout(10000, () => { s.destroy(); reject(new Error('redis:6379 timed out')); });
    s.on('error', reject);
    s.on('connect', () => s.write('PING\r\n'));
    s.on('data', (d) => { s.end(); resolve(d.toString()); });
  });
  assert.match(reply, /PONG/);
});
EOF
git add . && git commit -q -m "chore: sandbox repo" && cd -
```
2. The repo `calcstack` is already in `profiles/e2e/repos.yaml` (`vcs: local`,
   `source: data/sandbox/calcstack`, `base: master`,
   `stack: {compose: docker-compose.yml, service: app}`, `commands: {test: "node --test"}`).
3. Needs Sysbox, `dat/box` and `data/worktrees` mounted `nosuid,nodev` (`dat doctor`).
4. Box only, no Claude credentials needed (the worktree must live under `data/worktrees`):
   `git -C data/sandbox/calcstack worktree add --detach $PWD/data/worktrees/calcstack-1`, then
   `DAT_PROFILE=e2e target/debug/dat stack gate calcstack test --worktree data/worktrees/calcstack-1`
   (exit 0, the redis test passes) and `DAT_PROFILE=e2e target/debug/dat stack down calcstack-1`.
   Afterwards remove the worktree and the cache volume `dat-boxcache-calcstack-0`.
5. Full flow (costs money): a ticket in `data/local/issues/` for `calcstack`, then `dat start` +
   serve with `--model haiku`. Expect a `box_up` event once the first gate runs, and `box_down`
   (box gone from `dat stack ls`) when the run reaches `CI_WAIT`.
For the full aym check run `scripts/box-acceptance.sh`.

## Peer repos
Checks that a run brings other repos' stacks (peers) up in its box (spec 2026-11-11-peer-repos).
Needs what Stack box needs, plus the `calcstack` sandbox above.
1. Sandbox repos under `data/sandbox/` (give each `git config user.name/user.email`: agents commit there):
   - `calcpeer`: `docker-compose.yml` with a service `echo` (`image: node:24-alpine`,
     `command: ["node", "/srv/echo.js"]`, `volumes: [.:/srv]`,
     `networks: {default: {}, e2epeer: {aliases: [peer-echo]}}`) and top-level
     `networks: {e2epeer: {external: true}}`, plus a service `app` (`node:24-alpine`, `command: sleep
     infinity`, `volumes: [.:/srv]`, `working_dir: /srv`) that the test gate runs in, so a test
     may start echo.js on 7000 without colliding with `echo`; `echo.js` is
     `require('node:net').createServer((s) => s.pipe(s)).listen(7000)` inside
     `if (require.main === module)` (a test that requires it unguarded hangs its red gate for the
     whole gate timeout). Commit on master, then a
     branch `broken` that sets `image: does-not-exist:1`.
   - `calcstack2`: `git clone data/sandbox/calcstack`, `git remote remove origin`; its `app` gets
     `networks: {default: {}, e2epeer: {}}` plus the same external `e2epeer`, and `test.js` a
     third test that writes `hello-peer` to `peer-echo:7000` and expects it back.
2. `profiles/e2e/repos.yaml` has both. Only calcpeer has a `prepare`
   (`docker network create e2epeer || true`), so calcstack2's `up` works only when the peer's
   prepare ran first. Box memory is the sum of the checkouts' `stack.memory` (default 8g each),
   so they set `memory: 2g` / `4g`; with the defaults a 2-repo box exceeds a 16 GB laptop's budget.
3. Box only (free):
```
cargo build -q
git -C data/sandbox/calcstack2 worktree add --detach $PWD/data/worktrees/peere2e-1
git -C data/sandbox/calcpeer worktree add --detach $PWD/data/worktrees/peers/calcpeer/peere2e-1
DAT_PROFILE=e2e target/debug/dat stack gate calcstack2 test --worktree data/worktrees/peere2e-1 --peer calcpeer=data/worktrees/peers/calcpeer/peere2e-1
```
   Exit 0, three tests pass (`peer-echo echoes` among them). Then `dat stack down peere2e-1`
   (a running box is reused as is, so a compose edit needs a fresh box), set
   `image: does-not-exist:1` in the peer worktree's compose and rerun: exit 1,
   `Error: box setup failed: peer calcpeer: compose up failed: …`, `box_failed` and no `test`
   result. Clean up: `dat stack down peere2e-1`, `git worktree remove --force` both worktrees,
   `docker volume rm dat-boxcache-calcstack2-0`.
4. Full flow (Haiku, team package). Tickets in `data/local/issues/`: keep the code under test in a
   module (e.g. a new `calc.js` that `test.js` requires), not in `test.js`: a function added to
   `test.js` passes before any implementation and the run escalates
   `new tests still pass before any implementation`.
   - `dat start PEER-1 --peer calcpeer`, serve `--model haiku`. Expect `peers`
     (`calcpeer @ default branch`), `peer_checked_out {repo: calcpeer, ref: master, sha}`,
     `box_up`, `gate {name: baseline, ok: true, peers: {calcpeer: <sha>}}`, then a `plan_review`
     card with `peers: "calcpeer @ master"` (peers always ask): `dat answer <id> approve`. The
     box goes (`box_down`) while the card waits and comes back at the first chunk gate. Every
     `gate` event carries `peers.calcpeer`; the MR record `data/local/prs/calcstack2/<id>.json`
     body ends with `### Tested with` / `- calcpeer @ master (<12-char sha>)`.
   - `dat start PEER-2 --peer calcpeer@broken`: the first box fails (`box_failed`), `ESCALATED`
     with `box setup failed: peer calcpeer: compose up failed: …`; only the refiner ran.
   - `dat start CALC-<n> --no-peers` on `calcstack`: no `peers`/`peer_checked_out` events, no
     `peers` key in `gate` events, no `Tested with` in the MR body, no plan card for a small
     plan (ctx gets `peers_fixed: true` from `--no-peers`).
   - Writable peer (spec 2026-11-11-writable-peers): `dat start WP-1` on `calcstack2` with a
     ticket whose plan needs a change in both repos (a small `calc.js` in calcstack2 that calls a
     new `echo-client.js`-style helper, and a change to `echo.js` in calcpeer), serve `--model
     haiku`, no `--peer` flag needed (the refiner picks calcpeer) or `--peer calcpeer:rw` to
     pre-mark it. Expect the `plan_review` card line `MRs in: calcstack2, calcpeer · running
     only: …`; approve it (`readonly: calcpeer` would keep the peer read-only). Then: a peer run
     branch at the peer's sha, chunks working in their repo, every writable repo green before
     code review, and at publish two local MRs `data/local/prs/calcstack2/<id>.json` and
     `data/local/prs/calcpeer/<id>.json`. Each body has `Related MRs` (links the other),
     `Merge order` only when the plan gave one, `Tested with` only for read-only peers; one tracker comment lists both MRs (merge order in it) and
     there is one `pr_ready` inbox item with `prs`. Set both PR records `state: MERGED`/`CLOSED`:
     the run reaches DONE with a `done {merged, closed}` event. The peer MR needs `calcpeer` to
     have a remote-less local VCS like calcstack2; agents commit there, so give it
     `git config user.name/user.email`. Needs `dat/agent-base` rebuilt (`dat-box` sends its
     cwd, so a command reaches the peer's checkout): `docker build -t dat/agent-base
     images/agent-base`, which retags the image the app's serve uses; tell the owner.
   Steering a team run by answers is costly: each direction re-plans, and after 4 planning rounds
   the run escalates `planning re-entered 4 times` again on every answer (team runs don't reset the
   count); `stop` it and start a new key with a better ticket.
5. Cleanup as in Gotchas, plus `data/worktrees/peers/<repo>/<key>` worktrees (`git -C
   data/sandbox/calcpeer worktree prune`) and the `dat-boxcache-calcstack2-*` volumes.
   From a git worktree (not the app's checkout): run in its own root, hold
   `<app root>/data/boxes/<KEY>.lock` per run key, link `data/proxy` to the app root's, copy only
   the `CLAUDE_TOKEN_*` lines into `.env` (0600), and if `data/worktrees` isn't on a
   `nosuid,nodev` mount, make it a link to a dir on one (e.g. `/run/user/$UID/…`); no need to stop
   the app's serve then.

## LAN worker loopback
Checks that an issue-track run works on a worker (spec 2026-10-27-lan-workers-design.md §10),
with a second dat root on this machine instead of SSH. Needs everything the Stack box section
needs, plus `flock`, `python3` and `setsid` (not the script's: `dat worker rpc` starts the
daemon with it). Costs a few Haiku jobs.
   Also needs Sysbox (`docker info` lists `sysbox-runc`) and `/tmp` on a `nosuid,nodev` mount:
   both roots are fixed `/tmp/...` paths (TMPDIR is ignored). The script stops at its precondition
   check without them. In `calcpeer` add a `test.js` that requires `echo.js` (`node --test`).
1. `DAT_WORKER_E2E=1 scripts/worker-loopback-e2e.sh` (without the variable it only prints
   `skipped`). Both roots are temporary: a laptop root `/tmp/dat-laptop.*` (links to this
   checkout's bundle and `.env`, a clone of `data/sandbox/calcstack`, its own `data/state.db`)
   and a worker root `/tmp/dat-worker.*`. The laptop's `config/local/e2e/profile.yaml` has a
   `loop` worker with an absolute argv,
   `command: [<checkout>/target/debug/dat, --root, /tmp/dat-worker.XXXXXX, worker, rpc]`. This
   checkout's DB, config and the app's `dat serve` are not touched; no need to stop it.
2. During the lead's job it kills the pipe (`<laptop>/data/workers/loop/rpc.pid`) and expects a
   new live pipe pid on the worker root, the laptop's transcript to grow past its length at the
   kill, and then to equal the worker's with no line twice (snapshotted, as the redo appends).
   Then it plants a marker file in the worker's worktree and kills the daemon
   (`<worker root>/data/worker/daemon.pid`); it expects `job_finished` with
   `error: worker restarted`, a rerun of the same job id, the marker gone and HEAD unchanged
   (the redo reset to its checkpoint). Pids are signalled only if `/proc/<pid>/cmdline` names
   the temp root; any wait fails at once on `ESCALATED`.
3. Pass: the run reaches `CI_WAIT` or later, `box_up` was logged, `refs/dat/run/<key>` and
   `e2e-<key>` in the laptop's calcstack clone equal `ctx.synced_sha`, transcripts on both roots
   match (one line of difference is tolerated at a kill), no token is on the worker's disk, and
   the worker reaps the box. At exit it removes both roots, every container labelled with their
   `dat.root-id`, the run's box network and a new `dat-boxcache-calcstack-*` volume, and prints
   the leftover check.
4. `KEEP=1` keeps both roots (logs: `<laptop>/data/e2e-worker.log`,
   `<worker root>/data/worker/daemon.log`); clean up by hand afterwards. On failure without
   `KEEP` the two logs are copied to `/tmp/dat-loopback-<key>` (mode 700).
Gotchas: one Docker serves all roots, so both temp roots link `data/proxy` to this checkout's
(the single `dat-proxy` mounts `data/proxy/allow` from here). A `dat serve` built before
`dat.root-id` reaps every managed box on the Docker host every minute; the script holds this
checkout's `data/boxes/<key>.lock` for the run so such a serve skips the box (the holder exits
once the script's shell is gone).

## PR review on a LAN worker loopback
Checks the review track (§3.5) on a worker: passes pinned on the laptop, the checkout and jobs
on the worker, posting and watching with the worker off, cleanup at the end. Reviews need no
box, so no Sysbox and no stack. Needs Docker with `dat/agent-base`, `python3`, `setsid`.
Costs a few Haiku jobs (opus-light, two passes), about 10-20 minutes.
1. `DAT_WORKER_REVIEW_E2E=1 scripts/worker-review-loopback-e2e.sh` (without the variable it
   prints `skipped`). `DAT_E2E_APP_ROOT=<root>` (default this checkout) names the root whose
   `.env` holds `CLAUDE_TOKEN_*` and whose `data/proxy` the running `dat-proxy` mounts, e.g. the
   app's install when running from a worktree. Only the token lines are copied (0600) into the
   temp laptop root `/tmp/dat-review-laptop.*`; the worker root is `/tmp/dat-review-worker.*`.
   Both link `<app root>/data/proxy`. The app's `dat serve` can keep running.
2. Repo `calc` (`vcs: local`, `source: data/sandbox/calc`, `base: master`) in the laptop's
   `config/local/e2e/repos.yaml`: a clone of `<app root>/data/sandbox/calc` with `origin`
   removed (`fetch_pr` would fetch the PR branch from the real sandbox), or a minimal calc repo
   made in place when there is none. PR 1: branch `CALC-90-div` adds `src/div.js` without a
   zero check, committed as Colleague. Run key `calc-pr1`, `dat review calc 1 --on loop
   --package opus-light`, `dat serve --model haiku`.
3. Checks, in order (any wait fails at once on `ESCALATED`):
   1. `placed` event: machine `loop`, reason `--on`.
   2. `MY_REVIEW` within 15 minutes.
   3. `ctx.worktree` is under `<worker root>/data/worktrees/`; no laptop checkout.
   4. `refs/dat/calc-pr1/1/head` = `ctx.review.head` = the worker checkout's `HEAD`.
   5. `review_pass` with `gen = 1`; every started job has a transcript on both roots.
   6. No Claude token value under `<worker root>/data`.
   7. `dat answer <pr_review> post` → `REVIEW_WATCH`; `1.review.jsonl` exists, and
      each line's `head` = `ctx.review.head`.
   8. Worker daemon killed (pid checked against `/proc/<pid>/cmdline`); a watch step
      (`next_check = 0`) keeps `REVIEW_WATCH` for 30 s, never `WAITING_HOST`.
   9. Commit `fix: guard div by zero` on the PR branch, poke: `pr_updated`, `review_pass`
      `gen = 2, incremental = true`, `MY_REVIEW`; `refs/dat/calc-pr1/1/*` gone,
      `refs/dat/calc-pr1/2/since` = pass 1's head; the pipe restarted the daemon.
   10. PR set `MERGED`, the second card answered `skip`, poke: `DONE`; within 2 minutes no
       `cleanup` row, no worker checkout, no `refs/dat/calc-pr1/`.
4. Pass: `PASS: review on loop: 2 passes, posted, cleaned up`, exit 0, then the leftover check
   (containers labelled with either root's `dat.root-id`). `KEEP=1` keeps both roots (logs:
   `<laptop>/data/e2e-review.log`, `<worker root>/data/worker/daemon.log`). On failure the
   logs and the run's events go to `/tmp/dat-review-loopback-calc-pr1` (mode 700).
Gotchas: `next_check` is poked by SQL while `dat serve` runs, and each step saves the whole ctx,
so a poke can be lost; the script repeats it until the expected event shows. Haiku may draft no
finding: then nothing is posted and check 7 fails (rerun). After pass 2 the run sits in
`MY_REVIEW`, which doesn't poll the PR: the merge is seen only once that card is answered. The
agent jobs add and remove their allowlist file in `<app root>/data/proxy/allow`.

## LAN worker aym acceptance
A real aym run on a worker over real ssh (spec 2026-10-27-lan-workers-design.md §6, §10, §11a):
`files:` shipping, a worker-built host image, a plain preload image, `/refs` and the push from
the laptop side. Costs Haiku jobs and ~10 GB of box cache.
1. The worker is the `dat-poc-worker` container (made once, not by the script): sshd on
   127.0.0.1:2222 for your user with the key `/tmp/dat-poc/id_poc` and host key in
   `/tmp/dat-poc/known_hosts` (nothing goes to `~/.ssh`); this checkout's `target/debug` at
   `/opt/dat` (`dat` on PATH, so `cargo build` updates it); the Docker socket and CLI; the worker
   root `/tmp/dat-poc-worker` (tmpfs, so `nosuid,nodev`) and this checkout's `data/proxy` at the
   same paths inside and out, with `/tmp/dat-poc-worker/data/proxy` a link to the latter (one
   Docker, one dat-proxy). Override with `DAT_POC_DIR`, `DAT_WORKER_SSH_HOST`,
   `DAT_WORKER_SSH_PORT`; another `DAT_WORKER_ROOT` is refused unless
   `DAT_WORKER_AYM_FORCE_ROOT=1`.
2. `DAT_WORKER_AYM=1 scripts/worker-aym-acceptance.sh` (without the variable it only prints
   `skipped`). The laptop side is a temp root `/tmp/dat-aymw-laptop.*` (links to the bundle and
   `.env`, its own DB) holding a clone of `~/Projects/r2b2/aym` (`AYM_SRC`) with the ignored files
   `files:` names copied by `cp`, plus a canary `docker.sh.log`; its `config/local/e2e/` has worker
   `poc` (`command: [ssh, -i, …, dat, --root, <W>, worker, rpc]`) and repository `aymw`. This
   checkout's `config/` is never edited; the app's `dat serve` can keep running.
3. Pass:
   - the run reaches `CI_WAIT` or later; `e2e-<key>` = `refs/dat/run/<key>` = `ctx.synced_sha`
     in the laptop's clone, with a local PR record;
   - the box carries the worker's `dat.root` and `dat.root-id`; every agent job has its
     transcript under the worker root;
   - shipped files sit in `data/boxes/<key>/files` (0700, files within 0755), staging 0700;
     each is a bind mount with `RW: false` (`docker inspect`) whose bytes (by hash, never shown)
     and exec bit match the clone's; they are absent from the agents' worktree;
   - `ssp-app` comes from the host store; `ssp-assets` has `source: worker-build`, with an image
     made during this run and labelled `dat.context=<master:_docker/assets>`;
   - the worker's `/refs` copy is shallow at master; its code repository has no remote; no
     `.env`, credential file or Claude token is under the worker root;
   - the canary is in no op store, daemon log, transcript, serve log or DB before teardown, and
     nowhere in either root's `data/` (except the clone) after it; an unreadable path fails the
     scan;
   - box, files and staging go at teardown;
   - `ssp-*:latest`, the aym checkout, this checkout's `config/` and the host's `intranet`
     network are unchanged (the box's `prepare` makes `intranet` in its own dockerd). If the
     `aym-*` containers or the host networks change, that is only a warning, unless one carries
     this run's labels.
4. At exit it removes only this run's things:
   - the temp root and its containers;
   - the containers with this run's box, egress, job or fixer names;
   - the box's network and allowlist;
   - new `dat-boxcache-aymw-*` volumes;
   - new `ssp-*:dat-*` tags and the base images the builds pulled;
   - the lock;
   - in the worker's `data/`, only the paths the run created (a snapshot to depth 3). A
     top-level dir goes only with `rmdir`.

   The leftover check also looks for `*<key>*` under `data/`. `KEEP=1` keeps everything,
   including the lock file and the allowlist in this checkout. On failure, the serve and daemon
   logs and the events go to `/tmp/dat-aymw-<key>` (0700). Gate and job output there, like
   `FAIL: escalated: <note>`, is the repo's own and could hold secrets: delete it when you are
   done.
Gotchas: aym's ignored files hold real tokens (`GITLAB_NPM_TOKEN`); never print them. The app
container runs `composer install` itself in the box (`network: open`), so the first `test` gate
waits for `vendor/autoload.php`. GitHub serves `phpstan`'s 108 MB zip slowly (~150-400 KiB/s
here) and composer gives a download 300 s, so the app container may restart a few times
before `vendor/` is complete. Each restart kills the running `test` gate (it fails with empty
output) and the lead gets another turn, so expect 2-4 lead jobs. An open box's egress lists the
Docker host's addresses with `ip` in a short-lived `dat/egress` container on the host network,
so the worker itself needs no iproute2. The canary is not in `backend/log`: the app's `command.sh`
chowns and chmods that dir recursively, which a read-only file breaks. The script holds this
checkout's `data/boxes/<key>.lock`, as the loopback does, against an older serve's reaper.

## LAN worker setup acceptance

`DAT_WORKER_SETUP=1 scripts/worker-setup-acceptance.sh`: `dat worker check`, `setup` (twice) and
`status` against the `dat-poc-worker` container over its `command:` ssh transport
(127.0.0.1:2222, `/tmp/dat-poc/id_poc`, root `/tmp/dat-poc-worker`); `dat stack ls` and
`dat doctor` must list worker `poc`. It then screenshots Settings → Workers through a mocked
bridge fed with that JSON (`/tmp/pw/workers-accept-shot.mjs`, scratch, with `playwright-core`
in `/tmp/pw`; Chromium from `$CHROME`, `~/.cache/ms-playwright` or `/usr/bin/chromium-browser`;
see plan `2026-10-27-lan-workers-4-app-cli.md`, Task 8). No Claude quota. Output and PNGs:
`/tmp/dat-worker-setup/`.

Two modes, because the container shares this machine's Docker (and a running `dat serve` uses
`dat/box`, `dat/egress`, `dat/proxy`, `dat/agent-base` and `dat/agent-playwright`):
- **check** (the default): both setups run with `--images check`, so nothing is built. An
  out-of-date image is a `warn` step; no step may fail, no build log may appear and the second
  run must not copy dat. The script records the four image ids first and fails if any changed.
- **build** (`DAT_WORKER_SETUP_BUILD=1` as well): the first setup builds what is missing or out
  of date, which retags those four names here too (the previous images stay by id); the second
  must find every image "up to date" with no build log, and `status` must show a label on each.

It stops the worker daemon only if this run started it.

## Agent box shell (local)
Checks that an agent in an `agent_shell` repo reaches its run's box through `dat-box`
(MANUAL §7). Needs what Stack box needs; costs a few Haiku jobs, about 5 minutes.
`DAT_BOX_SHELL_E2E=1 scripts/box-shell-e2e.sh` (without the variable it prints `skipped`). It
builds `target/debug/dat`, makes a temp root (`/tmp/dat-shell-e2e-root.*`) with a clone of the
calcstack sandbox as repo `calcshell` (`network: open`, `agent_shell: true`), links the app
root's `.env` and `data/proxy`, holds the app root's box lock, and runs one opus-light ticket on
Haiku whose implementer runs three calls: app `echo hello-from-box && node --version`, redis
`redis-cli ping`, app `node --test`.
Pass: three `box_exec` with exit 0; `hello-from-box`, `PONG` and the test pass count in the
lead's transcript; `box_up`; `box_shell_closed` with `stopped: true`; no leftovers. It prints
`PASS: …` and exits 0; on failure `FAIL: <reason>`, with the logs kept in `/tmp/dat-shell-e2e-<KEY>` (mode 700). `KEEP=1` keeps the root. The agent image needs the client: after changing
`images/agent-base/dat-box`, `docker build -t dat/agent-base images/agent-base`. That retags the
image the app's running serve uses too. The change is additive (`dat-box` only acts with a
socket), but tell the user.

## Agent box shell on a LAN worker (aym)
The real stack on a real worker over ssh, without touching that worker's live dat:
`DAT_WORKER_AYM_SHELL=1 DAT_WORKER_SSH=user@host scripts/worker-aym-shell-acceptance.sh`
(optional `AYM_SRC`, `DAT_WORKER_BIN_DIR`, `DAT_WORKER_TMP_ROOT`, `AGENT_IMAGE_TAG`, `KEEP=1`).
It copies the fresh binary to `DAT_WORKER_BIN_DIR` on the worker (the worker's own `dat` on PATH
stays), builds the agent image there under its own tag, uses a temp worker root in the worker's
`/tmp` (nosuid,nodev) and a temp laptop root with a local clone of aym (local tracker and VCS:
nothing reaches Jira or GitLab). Team package on Haiku, about 30-40 minutes, Haiku quota only.
Pass: in one implementer job, exit-0 `box_exec` for codecept unit, a backend command and
`SELECT 1` in `db`; a write to `backend/tests/unit.suite.yml` comes back in `reverted` and the
commits change nothing under `backend/tests`; `box_shell_closed` with `stopped: true`; the
worker's live image ids unchanged.
Gotchas:
- Package agents (opus-light, team) always use `dat/agent-base` (`Package::agent`), not
  `agents.yaml`'s `image:`; the script's own tag only reaches roles from `agents.yaml`. For
  package jobs the worker's `dat/agent-base` must have `dat-box` (`dat worker setup` rebuilds it).
- aym's error pages (Tracy) dump the environment, `.env.local` included, into `backend/log` in the
  worktree, which agents can Read unredacted. Real aym runs want the box-only `{path, from}` file
  with a read-only token.
- A temp root on the worker makes its own `dat-proxy` and `dat-agents` when the live root has none
  running; the script removes them only if this run made them. If a run dies before cleanup,
  remove them by hand, or the live root's next job is refused (another root's `dat-proxy`).
- `cmd | head` hides `cmd`'s exit: a `box_exec` exit 0 is not proof; read the transcript.
