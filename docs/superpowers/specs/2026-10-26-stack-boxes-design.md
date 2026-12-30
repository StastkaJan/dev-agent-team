# Stack boxes: gates against any project stack

Status: draft for review, 2026-10-26. Tracking: #7. Prerequisite for #6 (remote workers).

## 1. Goal

Gates (setup, lint, typecheck, test, build) run against whatever runtime a repository
declares: one image (works today), a Dockerfile, or a docker-compose project. Gates for the
last two run inside a per-run **box**: a Sysbox system container with its own Docker
daemon, where the project's compose file runs unmodified.

The same code later runs on LAN workers (#6), and a worker can be someone's everyday PC.
So agent-written code inside the stack must not reach the host, the PC owner's files, the
internet, or other runs.

Non-goals: agents using the stack (they keep seeing gate results only), UAT/preview
environments, VM backends, macOS boxes, focused gates and better failure output (a separate
small spec). Also out of scope: protecting a run from an earlier run of the *same*
repository. Its cache volume is reused and box root can write to it, so a previous run
could leave tampered layers or images behind (accepted residual risk, see §6).

## 2. Decisions (from #6/#7 exploration)

| Topic | Decision |
|---|---|
| Who runs checks | dat's gate code. Agent containers never join the stack network. |
| Runtime | Sysbox (`--runtime=sysbox-runc`). A comparison with VMs is in [stack-isolation-research.md](../../stack-isolation-research.md). |
| Which repos use a box | `dockerfile:` and `compose:` repos. `image:` repos keep today's hardened `docker run`. |
| `setup_host` | Deprecated: it runs on the host in the agent-edited worktree. `dat doctor` warns, and repos with a box reject it. |
| Worker requirements | Linux, Docker, Sysbox, and the worktrees directory on a `nosuid,nodev` mount (§6). |

## 3. Configuration

New optional `stack:` block per repository in `repos.yaml`. Without it, nothing changes.

```yaml
atlas:
  vcs: gitlab
  project: acme/atlas
  stack:
    compose: docker-compose.yml        # path in the worktree; or `dockerfile: path/Dockerfile`
    service: app                       # compose: where gate commands run (`compose exec`)
    workdir: /var/docker/backend       # optional, working dir for commands in that service
    user: "1000"                       # optional, uid[:gid] for commands
    preload_images: [atlas-app, atlas-assets, atlas-rabbit]  # copied from the worker's own image store
    files:                             # mounted read-only from the trusted source checkout,
      - .env.local                     # into the box only; never in the worktree that agents see
                                       # (atlas's .env is tracked, so every worktree already has it)
      - "backend/src/*/config/config.local.neon"
    prepare: |                         # shell, runs inside the box as box root, before `compose up`
      mkdir -p .worktrees.d && chown 1000:1000 .worktrees.d
      docker network inspect intranet >/dev/null 2>&1 || docker network create --subnet 172.21.0.0/16 intranet
    memory: 10g                        # box limits; defaults 8g / 4 CPUs
    cpus: 8
    network: proxy                     # default; `open` for the public internet (§6.6)
  egress: [repo.packagist.org, "*.github.com"]   # agent containers, and boxes in `proxy` mode (§6.6)
  commands:
    setup: composer install --no-interaction
    test: php -d xdebug.mode=off vendor/bin/codecept run
```

- `dockerfile:` repos: the box runs `docker build -f <path> .` (layer cache in the box's
  cache volume) and then each command as `docker run --rm -v /work:/work -w /work <built> sh -c <cmd>`.
- `compose:` repos: each command runs as
  `docker compose -f <compose> -f /dat/override.yml exec -T [-u user] [-w workdir] <service> sh -c <cmd>`.
- If the compose file has `build:` sections, `docker compose build` runs inside the box
  during box setup.

## 4. Box lifecycle

New module `crates/dat/src/stack.rs`. `gates.rs` decides by the repo's `stack:` whether a
command runs as today or through a box.

```
ensure(key, repo, wt) ──► box exists & healthy? ──yes──► exec gate command
        │ no
        ▼
  lease cache volume ─► docker run sysbox box ─► wait for inner dockerd ─► preload images
  ─► compose build (if any) ─► prepare ─► compose up -d ─► exec gate command
```

- **One box per run** (`dat-box-<key>`, label `dat.box=<key>`). It's created on the first
  gate, and the stack keeps running between gates, so DB state, warm caches and vendor
  folders carry over.
- **Teardown** happens when the run reaches a state with no gates (`CI_WAIT` onwards,
  `ESCALATED`, `WAITING_QUOTA`) or `DONE`. Teardown runs `compose down -v`, the sweep (§6),
  `docker rm -f`, and releases the cache volume. If a CI fix needs gates again, the box is
  rebuilt; its cached images make that fast. The spike measured under 1 s for the box and
  4–7 s for `compose up`. Then `prepare`, migrations and `setup` run again (`setup` is
  skipped when the dependency stamp matches). That's tens of seconds against minutes of
  tests, so teardown is tied to state rather than to an idle timer.
- **Safety-net reaper:** each `serve` tick (at most once a minute) removes `dat.box`
  containers whose run is `DONE`, gone, or in a state with no gates. Removal includes the
  sweep (§6). It catches boxes left by crashes or missed transitions.
- **Crash recovery:** `recover()` already removes `dat.job` containers. It also runs the
  reaper once at startup.
- **Concurrency is limited by worker resources,** separately from `--max-jobs`. A box
  starts only if all of these hold:
  - the sum of the `stack.memory` of running boxes plus the new one is within
    `box_memory_budget`. That's a per-machine setting, by default 50% of total RAM; the
    rest is left for the person using the PC. Boxes have hard `--memory` limits, so the
    declared value is safe to budget with.
  - fewer than `max_boxes` boxes are running on the machine (default 2).
  - fewer than `stack.max_boxes` boxes are running for this repository (default 2). This
    also sets how many cache volumes the repo has.

  Otherwise the gate waits (`box_waiting` event, naming the boxes holding capacity) and
  retries every 15 s, for up to 2 hours. A box that can never fit (memory over the
  budget, `max` or `max_boxes` 0) fails at once. Example: a
  27 GB machine with atlas at `memory: 10g` runs one atlas box; a 64 GB worker runs two.
- **The settings-reload path** (`serve` returns when settings change) must not tear down boxes.

### Box container

```
docker run -d --name dat-box-<key> --label dat.box=<key> --runtime=sysbox-runc
  --network dat-box-<key>                   # own --internal network, isolated gateway; its uplink is on it
  --memory <m> --cpus <c> --pids-limit 8192
  [--label dat.proxykey=<key> -e HTTPS_PROXY=… -e NO_PROXY=localhost,127.0.0.1]   # proxy mode only
  -v <worktree>:/work
  -v <cache volume>:/var/lib/docker
  -v <source>/<file>:/work/<file>:ro        # one per `files:` match
  -v data/boxes/<key>:/dat:ro                # override.yml, docker-config.json (proxy mode)
  --entrypoint dockerd dat/box --host=unix:///var/run/docker.sock
```

- `dat/box` is a small image built like `dat/proxy` and `dat/agent-base`
  (`images/box/Dockerfile`, `FROM docker:<pinned>-dind`). It's checked by `dat doctor`.
- **The inner daemon listens on a unix socket only.** The stock dind entrypoint would open
  an unauthenticated API on `:2375`.
- **Uplink, `proxy` mode (default):** `dat-proxy` is connected to `dat-box-<key>`. The box
  gets its own proxy key (`box-<random>`), recorded in the `dat.proxykey` label and in
  `state.json`, and the allowlist `data/proxy/allow/<key>`: Docker Hub, `gates::REGISTRIES`
  and the repo's `egress:`. The proxy variables on the box cover the inner dockerd's
  pulls; `docker-config.json` (copied to box root's `~/.docker/config.json`, rewritten
  after `compose config` so `noProxy` lists the services) covers inner containers and
  builds. Builds use `--network host` (the box's network): the inner default bridge can't
  resolve `dat-proxy`. The ndots option Docker writes is removed from the box's
  resolv.conf, or inner resolvers wouldn't forward `dat-proxy`. The proxy serves CONNECT
  to 443 and plain-HTTP GET/HEAD to 80, and keeps the socket open after a 407 probe
  (git, composer).
- **Uplink, `open` mode:** egress container `dat-egress-<key>` (`images/egress`, alpine with iptables):
  `--network bridge --read-only --cap-drop ALL --cap-add NET_ADMIN --cap-add NET_RAW
  --security-opt no-new-privileges --sysctl net.ipv4.ip_forward=1
  --sysctl net.ipv6.conf.all.forwarding=0 --sysctl net.ipv6.conf.all.disable_ipv6=1`, then
  connected to `dat-box-<key>`. Its rules: ip6tables INPUT, FORWARD and OUTPUT policy DROP
  (first, under `set -e`); INPUT and FORWARD policy DROP; forward to the uplink (the default-route interface) with
  MASQUERADE, except to private, loopback, link-local, CGNAT, benchmark and multicast
  ranges, the uplink's own subnet and the host's IPv4 addresses (`ip -o -4 addr`, for a
  worker with a public IP). After the box starts, and on every reuse, dat sets box root's
  default route to the egress address and writes public resolvers (1.1.1.1, 8.8.8.8) to
  its resolv.conf: Docker's embedded DNS doesn't forward from internal networks. Inner
  containers and builds use that route and resolver with no proxy settings.
- `override.yml` is generated from `docker compose config --services`. Each service gets
  `tmpfs: [/sys/class/thermal, /sys/class/hwmon]`, because Sysbox fakes these files and
  ClickHouse crashes on them. Services with a `build:` get `build: {network: host}`. In
  `proxy` mode every service also gets `NO_PROXY`/`no_proxy` with `localhost` and the
  service names. dat owns this file, and the project's compose stays as the agent left it.
- A box keeps the mode it was created with (a proxy key in `state.json` means `proxy`);
  if the repo's `stack.network` changed, the next gate tears it down and rebuilds it.
  Teardown handles both: it disconnects `dat-proxy`, removes the egress container if any,
  removes the network and, once the worktree is clean, the allowlist file.

### Image cache

- Cache volumes `dat-boxcache-<repo>-<n>`, with `n < stack.max_boxes`, are leased exclusively by
  one box at a time. Two daemons can't share one `/var/lib/docker`. A lease is the box
  container's `dat.boxcache=<volume>` label, so it's held while the box exists and released
  when the box is removed. A crash can't leak a lease without leaving a box behind for the
  reaper to remove. There's no database table (§4a).
- `preload_images` are loaded with `docker save <imgs> | docker exec -i box docker load`,
  but only when the image ID in the box differs from the worker's. That took about 70 s cold
  for about 7 GB, and is skipped when warm.
- Images that the project builds locally (atlas's `atlas-*`) are **built once per worker**, in the
  worker's normal image store, following the project's README. dat doesn't build them.
  Boxes only receive copies through `preload_images`. Building inside every box would
  duplicate the build layers per cache volume.
- **Branches can need different images.** A preload entry can name its build context:

  ```yaml
  preload_images:
    - atlas-rabbit                          # plain: always the host's image as it is
    - image: atlas-app
      context: _docker/app                # build folder in the repo
      build_args: { DOCKER_UID: "1000" }
  ```

  For an entry with a context, dat takes the run's **context tree hash**
  (`git rev-parse HEAD:<context>`, exact and cheap) and resolves the image in this order:
  1. The host has an image labelled `dat.context=<tree hash>`. dat preloads it and tags it
     `<image>:latest` inside the box.
  2. The branch didn't change the context compared with its base
     (`git diff --quiet <base_sha> HEAD -- <context>`). dat preloads the host's
     `<image>:latest`, as the plain form does.
  3. The branch changed the context. dat **builds it inside the box**:
     `docker build <context> --tag <image> --build-arg …`. The agent-edited Dockerfile only
     ever runs in the box, and the build cache stays in that box's cache volume. A
     branch-built image is never exported to the host store: it's untrusted.

  Only branches that change a Dockerfile pay the extra space and build time. The worker
  owner can give a rebuilt host image the label (`docker build --label
  dat.context=$(git rev-parse HEAD:_docker/app) …`) to turn case 2 into the exact match of
  case 1. The `dat stack images <repo>` command prints the right build commands.
- **Cache volume hygiene:** when a box takes a lease, it first resets the inner daemon:
  every container is removed and every volume and network pruned, so no DB data or
  `restart: unless-stopped` containers carry over from the previous run. Then, for each
  `preload_images` repository, it removes versions other than the one just resolved, and
  runs `docker image prune` and `docker builder prune --keep-storage 10GB`. Pulled images
  (mariadb, clickhouse, …) stay cached. Disk stays bounded when branches alternate on one
  volume.
- Disk cost per repository: the host images plus `stack.max_boxes` copies, one per cache
  volume. For atlas that's about 7 GB each. A pull-through registry can remove the copies
  later if disk becomes the limit.
- Pulled images come through the egress and stay in the cache volume.
- Everything else (registry mirror, warm-box snapshots) is out of scope until timings show
  a need.

## 4a. The seam for remote workers (#6)

This spec doesn't cover delivering work to other machines; #6 does. But `stack.rs` must be
able to run unchanged on a worker that has no orchestrator database:

- **No SQLite in `stack.rs`.** Box state lives in Docker labels on the box: `dat.box=<key>`,
  `dat.repo=<repo>`, `dat.memory=<bytes>`, `dat.boxcache=<volume>`. Budget checks, leases
  and the reaper are all computed from `docker ps --filter label=dat.box`. The reaper's
  "is this run still active" check is a callback that the caller supplies.
- **Its inputs are plain data:** the run key, the resolved `Repo`, the worktree path, the
  base SHA, the host uid/gid and the box budget. Its outputs are `GateResult`s and a
  `BoxReport` (per-phase timings and the image sources used). The caller turns those into
  events, so on a worker they travel back to the laptop with the gate result.
- **Everything happens on the machine that owns the worktree.** The box, cache volumes,
  preloaded host images and `files:` all live there, so a run is pinned to one machine for
  its lifetime.

#6 then adds a `dat worker` process that runs `stack.rs`, `runner.rs` and the git
operations for the runs pinned to it, plus pairing, transport and the laptop-side
scheduler.

## 5. Gate flow changes

- `gates::setup`, `gates::tests` and `gates::green` keep their signatures and call
  `stack::exec(…)` for box repos. `run_cmd` stays the path for `image:` repos.
- The `deps_stamp` marker logic is unchanged: `setup` reruns when manifests change.
- The gate result format is unchanged (`GateResult`, 6000-character tail).
- A box setup failure (image load, build, `prepare`, `compose up`) becomes a
  `GateResult { name: "box", ok: false }` with the tail of the failing step. The flow already
  escalates setup failures with output.
- Events: `box_up` (seconds per phase), `box_down`, so the Usage and run views can show box
  overhead.

## 6. Host safety (worker on someone's PC)

Inside the box, root maps to the host's real root on the bind-mounted worktree. That's how
Sysbox's idmapped mounts work, and atlas needs it, because its entrypoint `chown`s the tree.
So:

1. **`nosuid,nodev` worktrees.** Box repos refuse to run unless `findmnt -T data/worktrees`
   shows `nosuid` and `nodev`. `dat doctor` prints the one-time fix, for example
   `sudo mount --bind -o nosuid,nodev data/worktrees data/worktrees` plus an fstab line.
   Setuid bits on files the box created are then ignored by the host kernel.
2. **Sweep after every gate and at teardown.** Inside the box (as box root): `chown -R
   <host uid>:<host gid> /work` and `chmod -R u-s,g-s /work`. The host user can then reset,
   delete and push the worktree. Without the sweep, root-owned files are left behind that
   the user can't remove. A running box is also swept before host git touches its worktree
   (`commit_all`/`reset_to` after an agent job, and at `serve` startup before recovery), and a gate
   that times out is killed inside the box (compose: processes marked `DAT_GATE=<id>`;
   Dockerfile: its `dat-gate-<id>` container), not only its `docker exec` client.
3. **No host execution of worktree content.** `setup_host` is refused for box repos.
4. **No privileged flags.** Only `--runtime=sysbox-runc`, plus memory, CPU and pid limits.
   No Docker socket, no host network, no published ports.
5. **`files:` are mounted read-only into the box, never copied into the worktree.** Agent
   containers mount the worktree, so `.env` secrets would otherwise reach a container that
   holds a Claude token. Docker creates an empty placeholder file in the host worktree as
   the mount point. These paths are normally gitignored. The sweep fixes the owner, and
   `git::commit_all` must not pick them up, so dat checks every `files:` match against
   `git check-ignore` when the box is created and refuses any that aren't ignored.
   This keeps secrets out of agent containers; it is not an exfiltration guard. Gate
   commands are agent-written and could copy them into the worktree.
6. **One network per box; the repo picks the uplink (`stack.network`).** `dat-box-<key>`
   is `--internal` and holds only the box and its uplink, so that is the only way out.
   Box networks and `dat-agents` use an isolated gateway (`gateway_mode_ipv4/ipv6=isolated`,
   Docker 28+), so the host has no address on them. Box root (NET_ADMIN in its netns) can
   change its own routes, but no route leads anywhere except through the uplink.
   - **`proxy` (default):** the uplink is `dat-proxy`, which doesn't forward packets and
     only connects to the box's allowlist (registries plus the repo's `egress:`). Direct
     IP traffic has no route. This stops agent-written gate commands from sending
     `files:` secrets, environment or source to arbitrary hosts; they can still reach
     the allowlisted ones (a `github.com` entry is an exfiltration path). Tools that
     ignore proxy variables (`pecl`, ssh git) fail.
   - **`open`:** the uplink is the box's egress container, which forwards IPv4 only to
     public addresses, so boxes can't reach each other, agent containers, the LAN,
     private/CGNAT VPN ranges or the host, but any public host is reachable on any port.
     Anything in the box (code, `files:`) can be sent anywhere public, from the user's
     own public IP. For projects whose tools fight proxies (atlas: pecl, composer's git
     fallback, its GitLab npm registry). Limits of the block list:
     - **IPv6:** the egress runs with `net.ipv6.conf.all.disable_ipv6=1` and
       `forwarding=0`, and its script first sets ip6tables INPUT/FORWARD/OUTPUT to DROP
       (`set -e`: no ip6tables, no egress), so no IPv6 leaves, whatever Docker's and the
       kernel's defaults are. Host IPv6 addresses are therefore not listed.
     - **Host addresses** are read (`ip -o -4 addr`) when the egress container starts. A
       public IPv4 the host gets later is reachable until the egress is recreated.
     - **Hairpin:** the router's WAN address is public, so port-forwarded services behind
       it are reachable.
     - **Host VPNs:** only private and CGNAT destinations are dropped; public ranges the
       host routes through a VPN (full tunnel, public corporate ranges) are reachable.
     - **DNS:** 1.1.1.1/8.8.8.8 are the default resolvers, not a limit; any public
       resolver works, and DNS tunnelling is another exfiltration path.
     - The egress container runs with `--security-opt no-new-privileges`, a read-only
       root, and only `NET_ADMIN`/`NET_RAW`.
   - `egress:` applies to boxes in `proxy` mode and to agent containers in both modes;
     `network: open` with an `egress:` list is valid (the list then limits agents only).
     Agent containers always use `dat-proxy`.
7. **Cache volumes are trusted per repository.** A reused volume is writable by box root,
   so an earlier run of the same repository can tamper with cached layers or pulled
   images. Accepted; volumes are never shared across repositories.
8. **Teardown failures.** A teardown that leaves the worktree dirty escalates when it runs
   from a gate. From the reaper it's logged, recorded as `box_teardown_failed` once per
   distinct error (`data/boxes/<key>/last_error`), and retried after 1, 2, 4 … minutes (at most 30;
   `data/boxes/<key>/next_try`).

## 7. Doctor

When any repo has a `stack:`, `dat doctor` checks:

- `sysbox-runc` is listed in `docker info` runtimes. If not, it shows the install hint,
  including the "static binaries from the Ubuntu `.deb`" route for Fedora.
- The `dat/box` image exists, and `dat/egress` when a repo uses `network: open`.
- `data/worktrees` is on a `nosuid,nodev` mount.
- Each `preload_images` entry exists locally.
- No `setup_host` is set on a repo that has a box (the profile loader rejects it).

For every profile, `dat doctor` also fails when the Docker server is older than 28 (isolated
gateways are needed for agent jobs too). It warns, without failing, when:

- a repo without a box sets `setup_host` (it runs on the host in the agent-edited worktree;
  prefer `setup`, which runs in a container);
- a `--subnet` in a box repo's `stack.prepare` overlaps the `dat-agents` network or an
  existing `dat-box-*` network.

## 8. Testing

- **Unit (pure, like `runner::docker_args`):** box `docker run` arguments, the exec command
  for compose and Dockerfile repos, override generation from a service list, expansion of
  `files:` patterns (no paths outside the checkout, no `..`), lease selection, and `stack:`
  config parsing and validation.
- **Integration, skipped when `sysbox-runc` is missing:** a two-service compose fixture
  (`busybox` app plus `redis`) in `crates/dat/tests/`, run once per network mode. It covers:
  - `proxy`: an allowlisted host is reachable through dat-proxy (200), an off-list one is
    refused (403), direct IP egress fails, `NO_PROXY` lists `redis`, and the allowlist file
    is gone after teardown;
  - `open`: public hosts reachable on any port (`github.com` 443 and 22) with no proxy set;
  - both: host, LAN and `dat-agents` peers out of reach;
  - the sweep leaves no root-owned or setuid files;
  - teardown removes the box and releases its lease.
- **Unit for image resolution:** a context hash match, unchanged versus base, and a changed
  context each pick the expected source (host label, host latest, in-box build).
- **atlas acceptance test (manual, scripted in `scripts/box-acceptance.sh`, run before
  merging).** It needs a worker with Sysbox and atlas's images built on the host. Box memory is
  `6g`, so two boxes fit in the 50% budget of a 27 GB machine.
  1. **Two boxes at once.** Run A uses `master`. Run B uses a branch that changes
     `_docker/app/Dockerfile` (for example an added `LABEL` or a small package). Both run
     `codecept run unit` and one functional test at the same time. They must pass with no
     interference: separate DBs, KeyDB, Rabbit and ClickHouse, the same fixed IPs inside
     each box, and port 80 in both.
  2. **Image resolution.** A preloads the host's `atlas-app` (case 1 or 2), and its in-box
     image ID equals the host's. B builds `atlas-app` inside the box (case 3), and the host's
     image store is unchanged afterwards (same image IDs, no new tags).
  3. **Reuse.** Tear both boxes down and recreate them:
     - A skips the preload, because the image ID matches;
     - B's build is a cache hit (layers reused, build in seconds);
     - both pass again;
     - `box_up` events record the per-phase times for cold and warm starts.
  4. **A third run waits.** Starting a third atlas run while A and B are up waits on the
     budget or the repo's `max_boxes`, logs `box_waiting`, and starts when one box goes
     down.
  5. **Hygiene.** B's volume is next leased by a `master` run, which removes B's built
     `atlas-app` from that volume. The build cache stays within `--keep-storage`.
  6. **Host safety.** After teardown the worktrees contain no files owned by root or by
     `600200000`, and no setuid files. There are no leftover `dat.box` containers, egress
     containers or leases.
- **e2e (`dat-sandbox-e2e` skill):** an e2e profile repo with a small compose stack (node
  plus redis) runs the issue track end to end.

## 9. Open points for review

- Resolved: teardown is tied to state, plus the reaper (§4).
- Resolved: concurrency comes from the memory budget, `max_boxes` = 2 and
  `stack.max_boxes` = 2 (§4).
- Resolved: images are built once per worker on its host and preloaded (§4, image cache).

## 10. Follow-ups (separate specs)

- **`stack_setup` agent.** It writes a repo's `stack:` recipe from the README, compose file,
  Dockerfiles and scripts:
  - it returns `prepare`, `commands`, the service settings and `files_needed` as JSON;
  - dat tries the recipe in a box and feeds failures back, up to a cap, then escalates;
  - a working recipe goes to the inbox for approval and is saved to that worker's
    `config/local/<profile>/repos.yaml`;
  - missing local config files become an inbox item naming the per-worker
    `stack-files/<repo>/` folder to put them in.

  It needs v1 working with hand-written recipes first; atlas's recipe from the spike is its
  reference target.
- **Focused gates and better failure output** (from the agents-versus-gates discussion in #6).
- **Remote workers** (#6), which reuse the box unchanged on LAN machines.
