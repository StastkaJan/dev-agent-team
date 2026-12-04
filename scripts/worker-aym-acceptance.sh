#!/usr/bin/env bash
# LAN workers, Plan 2 acceptance (spec 2026-10-27-lan-workers-design.md §6, §10, §11a): a real aym
# issue-track run on the dat-poc-worker container, reached over real ssh at 127.0.0.1:2222. The
# container shares this machine's Docker and Sysbox, and the worker root has the same path here
# and there. Covers `files:` shipping, a worker-built host image (ssp-assets, whose context needs
# the shipped injector.sh), a plain preload image (ssp-app, from the shared image store), /refs
# copies and the box on the worker; the push and the PR stay on the laptop side.
# Costs Haiku agent jobs and ~10 GB of box cache, so it runs only with DAT_WORKER_AYM=1.
#
# The laptop side is a temp root (/tmp/dat-aymw-laptop.*): links to this checkout's bundle and
# .env, its own config/local/e2e (worker `poc`, repository `aymw`), its own data/state.db and a
# throwaway clone of aym. This checkout's config/ and DB and the app's `dat serve` are not
# touched. Shared with this checkout: data/proxy (the one dat-proxy mounts its allow/ dir; the
# worker root links to it too) and a lock on data/boxes/<key>.lock that keeps an older serve of
# this checkout (whose reaper predates `dat.root-id`) from reaping the run's box.
# The aym checkout, the aym-* containers, the intranet network and ssp-*:latest are only looked
# at. Nothing here prints the contents of aym's ignored files (they hold real tokens).
#
# The worker (controller-owned, not made here): container dat-poc-worker with sshd on
# 127.0.0.1:2222, this checkout's target/debug at /opt/dat (`dat` on PATH), the Docker socket and
# CLI, $W (on a nosuid,nodev mount) and this checkout's data/proxy at the same paths inside.
set -euo pipefail
if [ "${DAT_WORKER_AYM:-}" != 1 ]; then
  echo "skipped: set DAT_WORKER_AYM=1 (an aym run on the dat-poc-worker container; runs Haiku jobs on your Claude credentials)"
  exit 0
fi
cd "$(dirname "$0")/.."
ROOT=$PWD
unset DAT_ROOT
export CARGO_HOME=${CARGO_HOME:-/tmp/dat-cargo-home} DAT_PROFILE=e2e
DAT=$ROOT/target/debug/dat
AYM_SRC=${AYM_SRC:-$HOME/Projects/r2b2/aym}
W=${DAT_WORKER_ROOT:-/tmp/dat-poc-worker}
POC=${DAT_POC_DIR:-/tmp/dat-poc} # id_poc and known_hosts for the container's sshd
SSH_HOST=${DAT_WORKER_SSH_HOST:-$(id -un)@127.0.0.1}
SSH_PORT=${DAT_WORKER_SSH_PORT:-2222}
SSH=(ssh -i "$POC/id_poc" -o "UserKnownHostsFile=$POC/known_hosts" -o BatchMode=yes -o ConnectTimeout=10 -p "$SSH_PORT" -- "$SSH_HOST")
KEY=AYMW-$(date +%s)
REPO=aymw
LOCK=$ROOT/data/boxes/$KEY.lock
CANARY=DAT-CANARY-$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')
# An ignored path in a directory the tree already has, that nothing in aym's stack touches
# (backend/log is chowned and chmodded -R by the app's command.sh, which a read-only file breaks).
CANARY_REL=docker.sh.log
PATTERNS=(.env.local "backend/src/**/config.local.neon" _docker/app/injector.sh _docker/assets/injector.sh)
# Set as they are made; the trap copes with any of them still empty.
L='' SRC='' SERVE='' LOCKER='' TOKENS='' W_BEFORE='' WSNAP='' WSNAP_READ='' W_ID='' L_ID='' PROXYKEY=''
VOLS_BEFORE='' VOLS_READ='' TAGS_BEFORE='' TAGS_READ='' ALLOW_BEFORE='' IDS_BEFORE=''

sql() { python3 -I -c 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); [print(*r, sep="\t") for r in c.execute(sys.argv[2], sys.argv[3:])]' "$L/data/state.db" "$@"; }
die() { echo "FAIL: $*" >&2; exit 1; }
ok() { echo "ok: $*"; }
state() { [ -f "$L/data/state.db" ] && sql "SELECT state FROM issues WHERE key = ?" "$KEY"; true; }
not_escalated() {
  [ "$(state)" != ESCALATED ] || die "escalated: $(sql "SELECT json_extract(ctx, '$.note') FROM issues WHERE key = ?" "$KEY")"
}
wait_for() { # <what> <seconds> <command…>
  local what=$1 secs=$2; shift 2
  for ((i = 0; i < secs; i++)); do not_escalated; "$@" && return 0; sleep 1; done
  die "timed out after ${secs}s waiting for $what (state $(state))"
}
wssh() { "${SSH[@]}" "$@"; }
# A pid from a pid file, only if that process runs on <root> (its command line names it).
pid_on() { # <pid file> <root>
  local p; p=$(cat "$1" 2>/dev/null) || return 1
  [[ $p =~ ^[0-9]+$ ]] && { tr '\0' '\n' < "/proc/$p/cmdline"; } 2>/dev/null | grep -qxF -- "$2" && echo "$p"
}
# The worker's daemon (its pid lives in the container's pid namespace): signalled over ssh, and
# only if its command line names $W.
signal_daemon() { # <signal>
  wssh "p=\$(cat '$W/data/worker/daemon.pid' 2>/dev/null) && case \$p in *[!0-9]*|'') exit 1;; esac \
    && tr '\\0' '\\n' < /proc/\$p/cmdline 2>/dev/null | grep -qxF -- '$W' && kill -$1 \$p" 2>/dev/null
}
stop_daemon() { signal_daemon TERM && sleep 2 && signal_daemon KILL; true; }
ssp_latest() { for i in ssp-app ssp-assets ssp-rabbit; do docker image inspect -f '{{.Id}}' "$i:latest" 2>/dev/null || echo "-"; done; }
image_tags() { docker images --format '{{.Repository}}:{{.Tag}}' | grep -v '<none>' | sort -u; }
aym_containers() { docker ps -a --filter name='^aym-' --format '{{.ID}} {{.State}} {{.Image}}' | sort; }
checkout_state() { git -C "$AYM_SRC" --no-optional-locks status --porcelain=v1 | md5sum; git -C "$AYM_SRC" for-each-ref --format='%(refname) %(objectname)' | md5sum; }
config_state() { (cd "$ROOT" && find config -type f -print0 | sort -z | xargs -0 md5sum | md5sum); }
leftovers() { # containers of this run only: the temp laptop root's, and the worker's by this run's key
  { [ -n "$L_ID" ] && docker ps -aq --filter "label=dat.root-id=$L_ID"
    docker ps -aq --filter "label=dat.box=$KEY"; docker ps -aq --filter "label=dat.egress=$KEY"
    docker ps -aq --filter label=dat.job --filter "name=dat-$KEY-"; docker ps -aq --filter "name=dat-fix-$KEY"; } | sort -u
}
# Paths in the worker's data/ to depth 3 (data/worker/ops/<op>, data/jobs/<job>, …).
wsnap() { (cd "$W/data" && find . -mindepth 1 -maxdepth 3 2>/dev/null | sort); }
depth() { local s=${1//[!\/]/}; echo "${#s}"; }
# Box root may have left root-owned files: those go through a throwaway container.
wrm() { rm -rf "$1" 2>/dev/null || docker run --rm --network none --entrypoint rm -v "$W/data:$W/data" dat/box -rf "$1" >/dev/null 2>&1; }
# Only what this run made in the worker's data/: each new path whose parent was there before
# (or is a new top-level dir) goes whole; a new top-level entry itself only with rmdir, once
# emptied. Nothing that existed before the run is removed.
clean_worker() {
  local p parent new
  new=$(comm -13 <(echo "$WSNAP") <(wsnap))
  while IFS= read -r p; do
    [ -n "$p" ] || continue
    parent=$(dirname "$p")
    if [ "$(depth "$p")" = 1 ]; then
      if [ -d "$W/data/$p" ] && [ ! -L "$W/data/$p" ]; then rmdir "$W/data/$p" 2>/dev/null; else rm -f "$W/data/$p"; fi
    elif [ "$(depth "$parent")" = 1 ] || grep -qxF -- "$parent" <<<"$WSNAP"; then
      wrm "$W/data/$p"
    fi
  done < <(echo "$new" | awk -F/ '{print NF "\t" $0}' | sort -rn | cut -f2-)
}
# The canary's bytes in none of <roots> (the clone, data/sandbox, is skipped). Unreadable paths
# fail the scan instead of being skipped. Prints file names, never contents.
canary_scan() { # <when> <roots…>
  local when=$1 r hits errs rc; shift
  local roots=(); for r in "$@"; do [ -e "$r" ] && roots+=("$r"); done
  hits=$(mktemp /tmp/dat-aymw-scan.XXXXXX); errs=$(mktemp /tmp/dat-aymw-scan.XXXXXX)
  rc=0; grep -rlaF --devices=skip --exclude-dir=sandbox -- "$CANARY" "${roots[@]}" >"$hits" 2>"$errs" || rc=$?
  if [ -s "$hits" ]; then r=$(tr '\n' ' ' < "$hits"); rm -f "$hits" "$errs"; die "$when: a shipped file's contents reached $r"; fi
  if [ -s "$errs" ] || [ "$rc" -gt 1 ]; then r=$(head -5 "$errs" | tr '\n' ' '); rm -f "$hits" "$errs"; die "$when: the canary scan could not read everything (exit $rc): $r"; fi
  rm -f "$hits" "$errs"
  ok "$when: canary in none of ${roots[*]} (data/sandbox, the clone, excluded)"
}
# The base images the two context builds may pull (removed afterwards if this run pulled them).
base_images() { [ -n "$SRC" ] && for c in _docker/assets _docker/rabbit; do git -C "$SRC" show "master:$c/Dockerfile" | awk 'toupper($1) == "FROM" {print $2}'; done; true; }

cleanup() {
  local rc=$? p f
  set +e
  [ -z "$L_ID" ] && [ -n "$L" ] && L_ID=$(cat "$L/data/root-id" 2>/dev/null)
  [ -n "$TOKENS" ] && rm -f "$TOKENS"
  [ -n "$SERVE" ] && { kill "$SERVE" 2>/dev/null; wait "$SERVE" 2>/dev/null; }
  if [ -n "$L" ] && p=$(pid_on "$L/data/workers/poc/rpc.pid" "$W"); then kill "$p" 2>/dev/null; fi
  [ -n "$WSNAP_READ" ] && stop_daemon
  if [ "${KEEP:-}" = 1 ]; then
    echo "kept: laptop root $L, run $KEY, worker data under $W, box cache, images (lock $LOCK held by pid $LOCKER until this shell's pid $$ is gone)"
    return
  fi
  if [ "$rc" != 0 ] && [ -n "$L" ]; then # the logs outlive the roots, readable only by you
    mkdir -p "/tmp/dat-aymw-$KEY" && chmod 700 "/tmp/dat-aymw-$KEY"
    cp "$L/data/e2e-aym-worker.log" "$W/data/worker/daemon.log" "/tmp/dat-aymw-$KEY/" 2>/dev/null
    sql "SELECT seq, kind, json FROM events WHERE team_id = ? ORDER BY seq" "$KEY" > "/tmp/dat-aymw-$KEY/events.tsv" 2>/dev/null
    echo "logs: /tmp/dat-aymw-$KEY"
  fi
  local c k n
  for c in $(leftovers); do # a box's allowlist is named by its label; it lives in this checkout
    k=$(docker inspect -f '{{index .Config.Labels "dat.proxykey"}}' "$c" 2>/dev/null)
    [[ $k =~ ^box-[0-9a-f]+$ ]] && rm -f "$ROOT/data/proxy/allow/$k"
  done
  [[ $PROXYKEY =~ ^box-[0-9a-f]+$ ]] && rm -f "$ROOT/data/proxy/allow/$PROXYKEY"
  leftovers | xargs -r docker rm -f >/dev/null 2>&1
  for n in $(docker network ls -q --filter "label=dat.box=$KEY"); do
    docker network disconnect -f "$n" dat-proxy >/dev/null 2>&1
    docker network rm "$n" >/dev/null 2>&1
  done
  # Only cache volumes and image tags this run made (the lists before it were read).
  [ -n "$VOLS_READ" ] && comm -13 <(echo "$VOLS_BEFORE" | sort) <(docker volume ls -q --filter "name=dat-boxcache-$REPO-" | sort) \
    | xargs -r docker volume rm >/dev/null 2>&1
  if [ -n "$TAGS_READ" ]; then
    for t in $(comm -13 <(echo "$TAGS_BEFORE") <(image_tags)); do
      if [[ $t == ssp-*:dat-* ]] || base_images | grep -qxF -- "$t"; then docker rmi "$t" >/dev/null 2>&1; fi
    done
  fi
  [ -n "$LOCKER" ] && kill "$LOCKER" 2>/dev/null
  rm -f "$LOCK"
  [ -n "$WSNAP_READ" ] && clean_worker
  [ -n "$L" ] && rm -rf "$L"
  local left="" wleft
  left+=$(leftovers)$(docker network ls -q --filter "label=dat.box=$KEY")
  if [ -n "$WSNAP_READ" ]; then
    wleft=$(comm -13 <(echo "$WSNAP") <(wsnap); find "$W/data/" -maxdepth 4 -name "*$KEY*" 2>/dev/null)
    [ -n "$wleft" ] && left+=" in $W/data: $(echo "$wleft" | sort -u | tr '\n' ' ')"
    [ "$(ls -A "$W")" = "$W_BEFORE" ] || left+=" new in $W: $(comm -13 <(echo "$W_BEFORE") <(ls -A "$W") | tr '\n' ' ')"
  fi
  [ -n "$VOLS_READ" ] && left+=$(comm -13 <(echo "$VOLS_BEFORE" | sort) <(docker volume ls -q --filter "name=dat-boxcache-$REPO-" | sort))
  [ -e "$LOCK" ] && left+=" $LOCK"
  [ -n "$L" ] && [ -e "$L" ] && left+=" $L"
  [[ $PROXYKEY =~ ^box-[0-9a-f]+$ ]] && [ -e "$ROOT/data/proxy/allow/$PROXYKEY" ] && left+=" allow/$PROXYKEY"
  if [ -n "$left" ]; then echo "cleanup: leftovers of $KEY remain: $left" >&2; rc=1
  else echo "cleanup: no containers, networks, cache volumes, lock, allowlist or roots of $KEY remain${WSNAP_READ:+; $W/data holds only: $(ls -A "$W/data" | tr '\n' ' ')}"; fi
  [ -n "$ALLOW_BEFORE" ] && echo "cleanup: allowlists new since the start (another serve's or this run's): $(comm -13 <(echo "$ALLOW_BEFORE") <(ls "$ROOT/data/proxy/allow" | sort) | tr '\n' ' ')"
  exit "$rc"
}
trap cleanup EXIT

# Preconditions. Fixing them needs sudo or recreating the PoC container: the script does neither.
# Cleanup removes what this run made in the worker root; only the PoC's throwaway root by default.
[ "$W" = /tmp/dat-poc-worker ] || [ "${DAT_WORKER_AYM_FORCE_ROOT:-}" = 1 ] \
  || die "DAT_WORKER_ROOT=$W is not the PoC's /tmp/dat-poc-worker; set DAT_WORKER_AYM_FORCE_ROOT=1 to run (and clean up) there"
[ -d "$AYM_SRC/.git" ] || die "AYM_SRC=$AYM_SRC is not an aym checkout"
docker info --format '{{json .Runtimes}}' | grep -q sysbox-runc || die "Sysbox is needed: the worker shares this Docker"
for i in dat/box dat/egress ssp-app; do
  docker image inspect "$i" >/dev/null 2>&1 || die "image $i is missing here (docs/MANUAL.md §7, one-time worker setup; ssp-app as aym's README says)"
done
grep -q '^CLAUDE_TOKEN_' "$ROOT/.env" 2>/dev/null || die "no CLAUDE_TOKEN_* in $ROOT/.env"
[ -r "$POC/id_poc" ] && [ -r "$POC/known_hosts" ] || die "$POC/id_poc and $POC/known_hosts (the PoC container's key and host key) are missing"
wssh true || die "ssh -p $SSH_PORT $SSH_HOST failed: is dat-poc-worker running?"
wssh 'command -v dat && command -v git && command -v docker && command -v findmnt && command -v setsid' >/dev/null || die "the worker lacks one of dat, git, docker, findmnt, setsid"
[ -d "$W/data" ] || die "$W/data is missing (the controller's worker root)"
opts=$(wssh "findmnt -no OPTIONS --target '$W/data'")
[[ $opts == *nosuid* && $opts == *nodev* ]] || die "$W must be on a nosuid,nodev mount inside the worker (it has $opts)"
# One Docker serves all roots, so the one dat-proxy must read the worker's allowlists too (spec §11a).
[ "$(readlink "$W/data/proxy")" = "$ROOT/data/proxy" ] || die "$W/data/proxy must be a link to $ROOT/data/proxy"
wssh "test -d '$ROOT/data/proxy/allow'" || die "the worker can't see $ROOT/data/proxy; mount it at the same path in the container"
wssh "test ! -e '$W/data/worker/daemon.pid'" || die "$W/data/worker/daemon.pid exists: a daemon of an earlier run may still be there"
W_BEFORE=$(ls -A "$W") WSNAP=$(wsnap) && WSNAP_READ=1

# The worker runs this build: its /opt/dat is target/debug.
cargo build -q -p dat
wssh "dat --help" >/dev/null || die "the worker can't run the new dat"

L=$(mktemp -d /tmp/dat-aymw-laptop.XXXXXX)
SRC=$L/data/sandbox/$REPO
VOLS_BEFORE=$(docker volume ls -q --filter "name=dat-boxcache-$REPO-") && VOLS_READ=1
ALLOW_BEFORE=$(ls "$ROOT/data/proxy/allow" | sort)

# Guard against an older serve of this checkout reaping the box (see the header). The holder
# lets go once this script is gone, even after a SIGKILL.
mkdir -p "$ROOT/data/boxes"
( flock -n 9 || exit 1; while kill -0 $$ 2>/dev/null; do sleep 5 9>&-; done ) 9>"$LOCK" &
LOCKER=$!
sleep 0.5
! flock -n "$LOCK" true || die "could not hold $LOCK"

# The laptop root: this checkout's bundle (links), its .env (linked, so no token copy).
# No images/: the laptop judges no worker images (worker::stale); this worker shares this
# machine's Docker, whose images carry no dat.setup label.
for d in profiles prompts schemas packages; do ln -s "$ROOT/$d" "$L/$d"; done
ln -s "$ROOT/.env" "$L/.env"
mkdir -p "$L/config/local/e2e" "$L/data/local/issues" "$L/data/sandbox"
cp "$ROOT/config/agents.yaml" "$L/config/agents.yaml"
echo e2e > "$L/config/active_profile"
ln -s "$ROOT/data/proxy" "$L/data/proxy"

# A throwaway clone without an origin, so nothing fetches from or writes to the checkout. The
# ignored files `files:` names are copied with cp, never shown.
git clone -q --single-branch --branch master "$AYM_SRC" "$SRC"
git -C "$SRC" remote remove origin
git -C "$SRC" config user.name "dat aym worker acceptance"
git -C "$SRC" config user.email aymw-acceptance@example.invalid
git -C "$AYM_SRC" ls-files -z --others --ignored --exclude-standard -- "${PATTERNS[@]}" \
  | (cd "$AYM_SRC" && xargs -0 -r cp --parents -t "$SRC")
printf '%s\n' "$CANARY" > "$SRC/$CANARY_REL"
git -C "$SRC" check-ignore -q "$CANARY_REL" || die "aym no longer ignores $CANARY_REL; pick another canary path"
SHIPPED=$(git -C "$SRC" ls-files --others --ignored --exclude-standard -- "${PATTERNS[@]}" "$CANARY_REL" | wc -l)
[ -f "$SRC/_docker/assets/injector.sh" ] || die "aym's checkout has no _docker/assets/injector.sh, which ssp-assets' build needs"
TREE=$(git -C "$SRC" rev-parse master:_docker/assets)
MASTER=$(git -C "$SRC" rev-parse master)
echo "laptop root $L, worker root $W over ssh -p $SSH_PORT $SSH_HOST, run $KEY; $SHIPPED files to ship, ssp-assets context tree $TREE"

# What must not change.
LATEST_BEFORE=$(ssp_latest)
AYM_BEFORE=$(aym_containers)
CHECKOUT_BEFORE=$(checkout_state)
CONFIG_BEFORE=$(config_state)
INTRANET_BEFORE=$(docker network inspect -f '{{.Id}}' intranet 2>/dev/null || echo -)
NETS_BEFORE=$(docker network ls -q | sort)
TAGS_BEFORE=$(image_tags) && TAGS_READ=1
IDS_BEFORE=$(docker images -aq --no-trunc | sort -u)

# Worker `poc` (real ssh, the PoC key; nothing is written to ~/.ssh) and repository aymw, in the
# laptop root's local layer.
cat > "$L/config/local/e2e/profile.yaml" <<EOF
workers:
  poc:
    root: $W
    jobs: 2
    command: [ssh, -i, $POC/id_poc, -o, UserKnownHostsFile=$POC/known_hosts, -o, BatchMode=yes, -o, ConnectTimeout=10, -p, "$SSH_PORT", --, $SSH_HOST, dat, --root, $W, worker, rpc]
EOF
cat > "$L/config/local/e2e/repos.yaml" <<EOF
$REPO:
  vcs: local
  source: $SRC
  base: master
  uat: none
  stack:
    compose: docker-compose.yml
    service: app
    workdir: /var/docker/backend
    user: "$(id -u)"
    memory: 6g
    cpus: 4
    network: open
    preload_images:
      - ssp-app
      - {image: ssp-assets, context: _docker/assets, build_args: {DOCKER_UID: "$(id -u)"}}
      - {image: ssp-rabbit, context: _docker/rabbit}
    files: [.env.local, "backend/src/**/config.local.neon", _docker/app/injector.sh, _docker/assets/injector.sh, $CANARY_REL]
    prepare: |
      mkdir -p .worktrees.d && chown $(id -u):$(id -g) .worktrees.d
      docker network inspect intranet >/dev/null 2>&1 || docker network create --subnet 172.21.0.0/16 intranet
  commands:
    test: timeout 1200 sh -c 'until [ -f vendor/autoload.php ]; do sleep 10; done' && php -d xdebug.mode=off vendor/bin/codecept run unit
EOF

cat > "$L/data/local/issues/$KEY.yaml" <<EOF
key: $KEY
summary: Note that this change came from a dat LAN worker
description: |
  Repository: $REPO. Add the file docs/dat-worker-poc.md with exactly one line:
  "This change was made by a dat run on a LAN worker." Change nothing else, and don't run
  the test suite yourself; the orchestrator does.
EOF

"$DAT" --root "$L" start "$KEY" --package opus-light --on poc
L_ID=$(cat "$L/data/root-id" 2>/dev/null || true)
"$DAT" --root "$L" serve --model haiku > "$L/data/e2e-aym-worker.log" 2>&1 &
SERVE=$!

# The worker's root id, once its daemon made one.
w_id() { [ -s "$W/data/root-id" ]; }
wait_for "the worker's root id" 600 w_id
W_ID=$(cat "$W/data/root-id")

# The box: on the worker, labelled with the worker's root, with the shipped files mounted.
box_exists() { [ -n "$(docker ps -q --filter "label=dat.box=$KEY")" ]; }
box_up_logged() { [ -n "$(sql "SELECT 1 FROM events WHERE team_id = ? AND kind = 'box_up'" "$KEY")" ]; }
wait_for "the box on the worker" 2400 box_exists
BOX=dat-box-$KEY
PROXYKEY=$(docker inspect -f '{{index .Config.Labels "dat.proxykey"}}' "$BOX" 2>/dev/null || true)
[ "$(docker inspect -f '{{index .Config.Labels "dat.root"}}' "$BOX")" = "$W" ] || die "the box isn't labelled dat.root=$W"
[ "$(docker inspect -f '{{index .Config.Labels "dat.root-id"}}' "$BOX")" = "$W_ID" ] || die "the box's dat.root-id is not the worker root's ($W_ID)"
ok "box $BOX labelled dat.root=$W dat.root-id=$W_ID"
wait_for "box_up" 3600 box_up_logged
BOXF=$W/data/boxes/$KEY/files
[ "$(stat -c %a "$BOXF")" = 700 ] || die "$BOXF is not 0700"
n=0
for f in "$BOXF"/*; do
  m=$((8#$(stat -c %a "$f")))
  (( (m & ~8#755) == 0 )) || die "$f has mode $(stat -c %a "$f"), beyond 0755"
  n=$((n + 1))
done
[ "$n" = "$SHIPPED" ] || die "$BOXF has $n files, $SHIPPED were shipped"
STAGE=$W/data/worker/files/$KEY
[ "$(stat -c %a "$STAGE")" = 700 ] || die "the staging dir $STAGE is not 0700"
[ "$(docker exec "$BOX" cat "/work/$CANARY_REL")" = "$CANARY" ] || die "the box doesn't see the shipped canary"
# Each copy is a read-only bind mount at its worktree path, with the clone's bytes (by hash,
# never shown) and exec bit, on the host and as the box sees it.
sha() { sha256sum | cut -d' ' -f1; }
mounts=$(docker inspect -f '{{range .Mounts}}{{.Source}}|{{.Destination}}|{{.RW}}{{"\n"}}{{end}}' "$BOX" | grep -F "$BOXF/" || true)
[ "$(grep -c . <<<"$mounts")" = "$SHIPPED" ] || die "the box mounts $(grep -c . <<<"$mounts") files from $BOXF, $SHIPPED were shipped"
while IFS='|' read -r msrc mdst mrw; do
  rel=${mdst#/work/}
  [ "$mrw" = false ] || die "the box mounts $rel read-write"
  [ -f "$SRC/$rel" ] || die "the box mounts $rel, which the clone doesn't have"
  cmp -s "$SRC/$rel" "$msrc" || die "the box's copy of $rel differs from the clone's"
  [ "$(sha < "$SRC/$rel")" = "$(docker exec "$BOX" cat "$mdst" | sha)" ] || die "the box reads other bytes at $mdst"
  { [ -x "$SRC/$rel" ] && [ -x "$msrc" ]; } || { [ ! -x "$SRC/$rel" ] && [ ! -x "$msrc" ]; } || die "$rel's exec bit differs from the clone's"
done <<<"$mounts"
WT=$(sql "SELECT json_extract(ctx, '$.worktree') FROM issues WHERE key = ?" "$KEY")
[[ $WT == "$W"/data/worktrees/* ]] && [ -d "$WT" ] || die "the run's worktree $WT is not on the worker"
for rel in "$CANARY_REL" .env.local _docker/assets/injector.sh; do
  [ ! -s "$WT/$rel" ] || die "the shipped $rel is in the worktree agents mount"
done
ok "$n shipped files in $BOXF (0700, files within 0755), staging 0700; $SHIPPED read-only mounts (RW false) matching the clone by hash and exec bit; absent from the worktree $WT"

# Images: ssp-assets built on the worker during this run, labelled by the base commit's
# context (its build needs the shipped injector.sh); ssp-app plain from the shared store.
IMAGES=$(sql "SELECT json_extract(json, '$.images') FROM events WHERE team_id = ? AND kind = 'box_up' ORDER BY seq LIMIT 1" "$KEY")
ASSETS=$(python3 -I - "$IMAGES" <<'PY'
import json, sys
by = {i["image"]: i for i in json.loads(sys.argv[1])}
assert by["ssp-app"]["source"] == "host", by.get("ssp-app")
assert by["ssp-assets"]["source"] == "worker-build", by.get("ssp-assets")
assert by["ssp-rabbit"]["source"] in ("worker-build", "host"), by.get("ssp-rabbit")
print(by["ssp-assets"]["id"])
PY
) || die "box_up images are not as expected: $IMAGES"
ok "box_up images: $IMAGES"
[ "$(docker image inspect -f '{{index .Config.Labels "dat.context"}}' "$ASSETS")" = "$TREE" ] || die "the box's ssp-assets $ASSETS is not labelled dat.context=$TREE"
! grep -qxF -- "$ASSETS" <<<"$IDS_BEFORE" || die "the box's ssp-assets $ASSETS existed before this run: not built by it"
ok "ssp-assets $ASSETS labelled dat.context=$TREE, tags: $(docker image inspect -f '{{join .RepoTags " "}}' "$ASSETS"), root label: $(docker image inspect -f '{{index .Config.Labels "dat.root"}}' "$ASSETS")"

# The run reaches its PR on the laptop.
reached_pr() { case "$(state)" in CI_WAIT|UAT|PR_READY|PR_MONITOR|DONE) return 0;; *) return 1;; esac; }
wait_for "the PR" 5400 reached_pr
echo "state: $(state)"

# Agent jobs ran on the worker; the push and the PR come from the laptop.
JOBS=$(sql "SELECT DISTINCT job_id FROM events WHERE team_id = ? AND kind = 'job_started'" "$KEY")
[ -n "$JOBS" ] || die "no agent jobs"
for j in $JOBS; do [ -s "$W/data/jobs/$j/stream.jsonl" ] || die "job $j has no transcript on the worker"; done
ok "agent jobs on the worker: $(echo $JOBS)"
SYNCED=$(sql "SELECT json_extract(ctx, '$.synced_sha') FROM issues WHERE key = ?" "$KEY")
[ "$(git -C "$SRC" rev-parse "refs/dat/run/$KEY")" = "$SYNCED" ] || die "refs/dat/run/$KEY is not ctx.synced_sha"
[ "$(git -C "$SRC" rev-parse "refs/heads/e2e-$KEY")" = "$SYNCED" ] || die "e2e-$KEY was not published from refs/dat/run/$KEY"
[ -n "$(git -C "$SRC" diff --name-only master "e2e-$KEY")" ] || die "the PR branch changes nothing"
grep -l "\"e2e-$KEY\"" "$L/data/local/prs/$REPO"/*.json >/dev/null || die "no local PR record for e2e-$KEY"
ok "e2e-$KEY = refs/dat/run/$KEY = $SYNCED in the laptop's clone, changes: $(git -C "$SRC" diff --name-only master "e2e-$KEY" | tr '\n' ' ')"
# The worker has no clone of aym and no git credentials.
[ -z "$(git --git-dir "$W/data/repos/remote/$REPO.git" remote)" ] || die "the worker's repository has a remote"
[ ! -e "$W/.env" ] || die "the worker root has an .env"
cred=$(find "$W" -xdev \( -name .git-credentials -o -name .netrc -o -name credentials.json \) -print -quit 2>/dev/null)
[ -z "$cred" ] || die "the worker root has $cred"
others=$(find "$W/data" -xdev -name .git -prune -print 2>/dev/null | grep -vF "$W/data/worktrees/" || true)
[ -z "$others" ] || die "the worker has a checkout outside its worktrees: $others"
TOKENS=$(mktemp /tmp/dat-aymw-tokens.XXXXXX)
grep '^CLAUDE_TOKEN_' "$ROOT/.env" | cut -d= -f2- | tr -d '"'"'" | grep -v '^$' > "$TOKENS" || true
[ -s "$TOKENS" ] || die "no token values read from $ROOT/.env"
! grep -rqsF -f "$TOKENS" "$W" || die "a Claude token reached the worker's disk"
rm -f "$TOKENS"; TOKENS=''
ok "worker repo $W/data/repos/remote/$REPO.git has no remote; no .env, credential files or Claude tokens under $W"
# /refs: a shallow copy of the laptop's master.
REFS=$W/data/repos/refs/$REPO.git
[ "$(git --git-dir "$REFS" rev-parse refs/remotes/origin/master)" = "$MASTER" ] || die "the worker's /refs copy of $REPO is not master"
[ -f "$REFS/shallow" ] || die "the /refs copy is not shallow"
ok "/refs copy $REFS: origin/master = $MASTER, shallow"
# File contents reach no op store, log, DB or transcript (the canary needs no secret).
canary_scan "before teardown" "$W/data/worker/ops" "$W/data/worker/daemon.log" "$W/data/jobs" \
  "$L/data/workers" "$L/data/jobs" "$L/data/e2e-aym-worker.log" "$L/data/state.db"

# Teardown takes the box, its files and the staged ones.
box_gone() { [ -z "$(docker ps -aq --filter "label=dat.box=$KEY")" ]; }
wait_for "the worker to reap the box" 600 box_gone
# The box goes first; the worktree sweep (a fixer container, up to 10 min) and then the box's
# dir and the staging follow.
torn_down() { [ ! -e "$W/data/boxes/$KEY" ] && [ ! -e "$STAGE" ]; }
wait_for "data/boxes/$KEY and the staged files to go after the box" 900 torn_down
ok "box, $W/data/boxes/$KEY and $STAGE gone after teardown"
# With the box's copies and the staging gone, the canary is nowhere in either root.
canary_scan "after teardown" "$W/data" "$L/data"

# Nothing of the user's moved. The aym-* containers and host networks can change by the
# user's own hand during a long run: only a sign of this run there fails.
[ "$(ssp_latest)" = "$LATEST_BEFORE" ] || die "an ssp-*:latest image changed"
[ "$(checkout_state)" = "$CHECKOUT_BEFORE" ] || die "the aym checkout changed"
[ "$(config_state)" = "$CONFIG_BEFORE" ] || die "this checkout's config/ changed"
[ "$(docker network inspect -f '{{.Id}}' intranet 2>/dev/null || echo -)" = "$INTRANET_BEFORE" ] || die "the host's intranet network changed"
ours=$(docker ps -aq --filter name='^aym-' --filter "label=dat.root-id=$W_ID"; docker ps -aq --filter name='^aym-' --filter "label=dat.box=$KEY")
[ -z "$ours" ] || die "host aym-* containers carry this run's labels: $ours"
[ "$(aym_containers)" = "$AYM_BEFORE" ] || echo "warning: the host's aym-* containers changed during the run (none with this run's labels)"
[ -z "$(docker network ls -q --filter "label=dat.box=$KEY")" ] || die "the run's box network remains"
new_nets=$(comm -13 <(echo "$NETS_BEFORE") <(docker network ls -q | sort))
[ -z "$new_nets" ] || echo "warning: new host networks (none with this run's labels): $new_nets"
ok "ssp-*:latest, the aym checkout, this checkout's config/ and the host intranet network unchanged; no host aym-* container or network of this run"

echo "PASS: $KEY ran on worker poc (ssh -p $SSH_PORT $SSH_HOST): files shipped and torn down, ssp-assets labelled $TREE, /refs synced, published from refs/dat/run/$KEY"
