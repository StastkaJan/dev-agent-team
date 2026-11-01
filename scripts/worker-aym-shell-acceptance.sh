#!/usr/bin/env bash
# Agent box shell on a real LAN worker: an aym issue-track run (repository `aymt`, with
# `agent_shell: true`) on the worker DAT_WORKER_SSH, reached over ssh. The implementer runs four
# `dat-box` calls in the aym box: the unit tests (codecept, waiting out composer install on a cold
# stack), `codecept --version`, `SELECT 1` against the db service, and an append to a read-only
# tests/ file that dat must put back. Passes when one closed job has the first three box_exec
# events with exit 0 and a closed implementer job made the tests/ call with files reverted.
# Costs Haiku agent jobs and a cold aym stack on the worker, so it runs only with
# DAT_WORKER_AYM_SHELL=1.
#
# Env: DAT_WORKER_SSH=user@host (required; BatchMode, your normal key), AYM_SRC (default
# ~/Projects/r2b2/aym), DAT_WORKER_BIN_DIR (where this checkout's dat is copied on the worker,
# absolute; default ~/.dat-boxshell there), DAT_WORKER_TMP_ROOT (the worker's temp root, on a
# nosuid,nodev mount; default /tmp/dat-<host>-boxshell), AGENT_IMAGE_TAG (built on the worker from
# images/agent-base, never the live dat/agent-base tag; default dat/agent-base:boxshell), KEEP=1.
#
# The laptop side is a temp root (/tmp/dat-aymshell-laptop.*): links to this checkout's bundle and
# .env, its own config (worker `lan`, repository `aymt`), data/state.db and a clone of aym (no
# origin) with aym's ignored config files copied in. Nothing reaches the tracker or GitLab. On the
# worker the live root and its binary are left alone; dat-proxy and dat-agents are removed only if
# this run made them (and the proxy mounts this run's root); new box cache volumes and ssp-*:dat-*
# tags are removed; the live image ids are compared before and after. The binary and the agent
# image tag stay on the worker for the next run. Secrets: aym's .env.local values are scanned for
# by value on both sides (file names only are printed) and logs holding one are deleted.
set -euo pipefail
if [ "${DAT_WORKER_AYM_SHELL:-}" != 1 ]; then
  echo "skipped: set DAT_WORKER_AYM_SHELL=1 and DAT_WORKER_SSH=user@host (an aym run with the agent box shell on a LAN worker; runs Haiku jobs on your Claude credentials)"
  exit 0
fi
cd "$(dirname "$0")/.."
ROOT=$PWD
unset DAT_ROOT
export CARGO_HOME=${CARGO_HOME:-/tmp/dat-cargo-home} DAT_PROFILE=e2e
DAT=$ROOT/target/debug/dat
WSSH=${DAT_WORKER_SSH:-}
AYM_SRC=${AYM_SRC:-$HOME/Projects/r2b2/aym}
TAG=${AGENT_IMAGE_TAG:-dat/agent-base:boxshell}
WNAME=lan
KEY=AYMT-$(date +%s)
REPO=aymt
PATTERNS=(.env.local "backend/src/**/config.local.neon" _docker/app/injector.sh _docker/assets/injector.sh)
LIVE_IMAGES="dat/agent-base:latest dat/box:latest dat/egress:latest dat/proxy:latest ssp-app:latest ssp-assets:latest ssp-rabbit:latest"
# Set as they are made; the trap copes with any of them still empty.
L='' SRC='' SERVE='' SECRETS='' OUT='' WR='' WBIN='' WR_MADE='' WR_ID=''
T_VOLS_BEFORE='' T_TAGS_BEFORE='' T_PROXY_BEFORE='' T_AGENTSNET_BEFORE=''

wssh() { ssh -o BatchMode=yes -o ConnectTimeout=15 "$WSSH" "$@"; }
sql() { python3 -I -c 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); [print(*r, sep="\t") for r in c.execute(sys.argv[2], sys.argv[3:])]' "$L/data/state.db" "$@"; }
die() { echo "FAIL: $*" >&2; exit 1; }
ok() { echo "ok: $*"; }
state() { [ -f "$L/data/state.db" ] && sql "SELECT state FROM issues WHERE key = ?" "$KEY"; true; }
live_ids() { wssh "for i in $LIVE_IMAGES; do docker image inspect -f '{{.Id}}' \$i 2>/dev/null || echo \"- \$i\"; done"; }

# Scan <worker paths> for any .env.local secret value (patterns over stdin, never printed). Prints file names only.
worker_scan() { wssh "grep -rlsaF --devices=skip -f /dev/stdin $* 2>/dev/null; true" < "$SECRETS"; }
laptop_scan() { grep -rlsaF --devices=skip --exclude-dir=sandbox -f "$SECRETS" "$@" 2>/dev/null || true; }

cleanup() {
  local rc=$? p f
  set +e
  echo "=== cleanup (rc $rc)"
  [ -n "$SERVE" ] && { kill "$SERVE" 2>/dev/null; wait "$SERVE" 2>/dev/null; }
  if [ -n "$L" ] && [ -n "$WR" ]; then
    p=$(cat "$L/data/workers/$WNAME/rpc.pid" 2>/dev/null) && [[ $p =~ ^[0-9]+$ ]] && tr '\0' '\n' < "/proc/$p/cmdline" 2>/dev/null | grep -qxF -- "$WR" && kill "$p" 2>/dev/null
  fi
  if [ -n "$WR_MADE" ]; then
    # The daemon of the temp root only (its command line names $WR).
    wssh "p=\$(cat $WR/data/worker/daemon.pid 2>/dev/null) && case \$p in *[!0-9]*|'') exit 0;; esac && tr '\\0' '\\n' < /proc/\$p/cmdline 2>/dev/null | grep -qxF -- '$WR' && { kill \$p; sleep 2; kill -KILL \$p 2>/dev/null; }; true"
  fi
  if [ "${KEEP:-}" = 1 ]; then
    [ -n "$SECRETS" ] && rm -f "$SECRETS"
    echo "kept: laptop root $L, worker root $WR on $WSSH, run $KEY, outputs $OUT (containers, volumes and tags too; clean up by hand)"
    exit "$rc"
  fi
  if [ "$rc" != 0 ] && [ -n "$L" ] && [ -n "$OUT" ]; then
    mkdir -p "$OUT/logs" && chmod 700 "$OUT/logs"
    cp "$L/data/e2e.log" "$OUT/logs/serve.log" 2>/dev/null
    sql "SELECT seq, kind, json_extract(json,'$.job_id'), json FROM events WHERE team_id = ? ORDER BY seq" "$KEY" > "$OUT/logs/events.tsv" 2>/dev/null
    cp -r "$L/data/jobs" "$OUT/logs/jobs" 2>/dev/null
    [ -n "$WR_MADE" ] && wssh "cat $WR/data/worker/daemon.log" > "$OUT/logs/worker-daemon.log" 2>/dev/null
    echo "logs: $OUT/logs"
  fi
  if [ -n "$WR_MADE" ]; then
    WR_ID=$(wssh "cat $WR/data/root-id 2>/dev/null" || true)
    wssh "set +e
      ids=\$( { [ -n '$WR_ID' ] && docker ps -aq --filter label=dat.root-id=$WR_ID; docker ps -aq --filter label=dat.box=$KEY; docker ps -aq --filter label=dat.egress=$KEY; docker ps -aq --filter name=dat-$KEY-; docker ps -aq --filter name=dat-fix-$KEY; } | sort -u)
      [ -n \"\$ids\" ] && docker rm -f \$ids >/dev/null
      for n in \$(docker network ls -q --filter label=dat.box=$KEY); do docker network disconnect -f \$n dat-proxy >/dev/null 2>&1; docker network rm \$n >/dev/null; done
      m=\$(docker inspect -f '{{range .Mounts}}{{if eq .Destination \"/allow\"}}{{.Source}}{{end}}{{end}}' dat-proxy 2>/dev/null)
      case \"\$m\" in $WR/*) [ '$T_PROXY_BEFORE' = none ] && docker rm -f dat-proxy >/dev/null && echo 'cleanup: removed dat-proxy (this run made it)';; esac
      if [ '$T_AGENTSNET_BEFORE' = none ] && docker network inspect dat-agents >/dev/null 2>&1; then
        c=\$(docker network inspect -f '{{range .Containers}}{{.Name}} {{end}}' dat-agents)
        [ -z \"\$c\" ] && docker network rm dat-agents >/dev/null && echo 'cleanup: removed dat-agents network (this run made it)'
      fi
      for v in \$(docker volume ls -q --filter name=dat-boxcache-$REPO-); do echo '$T_VOLS_BEFORE' | grep -qxF \"\$v\" || { docker volume rm \$v >/dev/null && echo \"cleanup: removed volume \$v\"; }; done
      for t in \$(docker images --format '{{.Repository}}:{{.Tag}}' | grep '^ssp-.*:dat-'); do echo '$T_TAGS_BEFORE' | grep -qxF \"\$t\" || { docker rmi \$t >/dev/null && echo \"cleanup: removed image tag \$t\"; }; done
      rm -rf $WR 2>/dev/null || docker run --rm --network none --entrypoint rm -v /tmp:/tmp dat/box -rf $WR
      [ -e $WR ] && echo 'cleanup: $WR remains'
      left=\$( { [ -n '$WR_ID' ] && docker ps -aq --filter label=dat.root-id=$WR_ID; docker ps -aq --filter label=dat.box=$KEY; docker network ls -q --filter label=dat.box=$KEY; } | sort -u)
      [ -n \"\$left\" ] && echo \"cleanup: worker leftovers: \$left\" || echo 'cleanup: nothing of $KEY left on the worker'
      true"
  fi
  if [ -n "$SECRETS" ] && [ -s "$SECRETS" ] && [ -n "$OUT" ] && [ -d "$OUT" ]; then
    for f in $(grep -rlsaF -f "$SECRETS" "$OUT"); do echo "cleanup: removed $f (held a .env.local value)"; rm -f "$f"; done
  fi
  [ -n "$L" ] && rm -rf "$L"
  [ -n "$SECRETS" ] && rm -f "$SECRETS"
  [ -n "$WBIN" ] && echo "kept on the worker: $WBIN and image $TAG"
  echo "cleanup done"
  exit "$rc"
}
trap cleanup EXIT

[ -n "$WSSH" ] || die "set DAT_WORKER_SSH=user@host"
case "$TAG" in dat/agent-base|dat/agent-base:latest) die "AGENT_IMAGE_TAG must not be the live tag $TAG";; esac
HOST=${WSSH#*@}
WR=${DAT_WORKER_TMP_ROOT:-/tmp/dat-$(tr -c 'A-Za-z0-9.\n-' _ <<<"$HOST")-boxshell}
[[ $WR == /* ]] || die "DAT_WORKER_TMP_ROOT must be absolute"
[ -d "$AYM_SRC/.git" ] || die "no aym checkout at $AYM_SRC (set AYM_SRC)"
grep -q '^CLAUDE_TOKEN_' "$ROOT/.env" 2>/dev/null || die "no CLAUDE_TOKEN_* in $ROOT/.env"
WHOME=$(wssh 'echo "$HOME"') || die "cannot ssh to $WSSH (BatchMode)"
BIN_DIR=${DAT_WORKER_BIN_DIR:-$WHOME/.dat-boxshell}
[[ $BIN_DIR == /* ]] || die "DAT_WORKER_BIN_DIR must be absolute"
wssh "test ! -e $WR" || die "$WR already exists on the worker"

cargo build -q -p dat
OUT=$(umask 077; mktemp -d "/tmp/dat-aym-shell-$KEY.XXXXXX")

# Worker snapshot: cleanup removes only what is new, and the live image ids must not change.
T_VOLS_BEFORE=$(wssh "docker volume ls -q --filter name=dat-boxcache-")
T_TAGS_BEFORE=$(wssh "docker images --format '{{.Repository}}:{{.Tag}}' | sort -u")
T_PROXY_BEFORE=$(wssh "docker container inspect dat-proxy >/dev/null 2>&1 && echo present || echo none")
T_AGENTSNET_BEFORE=$(wssh "docker network inspect dat-agents >/dev/null 2>&1 && echo present || echo none")
T_LATEST=$(live_ids)
echo "worker before: dat-proxy=$T_PROXY_BEFORE dat-agents=$T_AGENTSNET_BEFORE"

# This checkout's binary and agent image (with the dat-box client) on the worker.
WBIN=$BIN_DIR/dat
wssh "mkdir -p '$BIN_DIR' && cat > '$WBIN.new' && chmod 755 '$WBIN.new' && mv '$WBIN.new' '$WBIN'" < "$DAT"
tar -C "$ROOT/images/agent-base" -c . | wssh "docker build -q -t '$TAG' - >/dev/null" || die "building $TAG on the worker failed"
echo "worker: $WBIN copied, $TAG built"

wssh "mkdir -p $WR/data && chmod 700 $WR"; WR_MADE=1
opts=$(wssh "findmnt -no OPTIONS --target $WR/data")
[[ $opts == *nosuid* && $opts == *nodev* ]] || die "$WR not nosuid,nodev: $opts"

# Laptop root.
L=$(mktemp -d /tmp/dat-aymshell-laptop.XXXXXX)
SRC=$L/data/sandbox/$REPO
for d in prompts schemas packages images; do ln -s "$ROOT/$d" "$L/$d"; done
mkdir -p "$L/profiles/e2e" "$L/config/local/e2e" "$L/data/local/issues" "$L/data/sandbox"
for p in "$ROOT"/profiles/*; do [ "${p##*/}" = e2e ] || ln -s "$p" "$L/profiles/"; done
for f in "$ROOT"/profiles/e2e/*; do [ "${f##*/}" = repos.yaml ] || ln -s "$f" "$L/profiles/e2e/"; done
cp "$ROOT/profiles/e2e/repos.yaml" "$L/profiles/e2e/repos.yaml"
ln -s "$ROOT/.env" "$L/.env"
sed "s#^  image: dat/agent-base\$#  image: $TAG#" "$ROOT/config/agents.yaml" > "$L/config/agents.yaml"
grep -qxF "  image: $TAG" "$L/config/agents.yaml" || die "agents.yaml defaults.image not set to $TAG"
echo e2e > "$L/config/active_profile"

git clone -q --single-branch --branch master "$AYM_SRC" "$SRC"
git -C "$SRC" remote remove origin
git -C "$SRC" config user.name "dat aym shell e2e"
git -C "$SRC" config user.email aym-shell-e2e@example.invalid
git -C "$AYM_SRC" ls-files -z --others --ignored --exclude-standard -- "${PATTERNS[@]}" | (cd "$AYM_SRC" && xargs -0 -r cp --parents -t "$SRC")
SHIPPED=$(git -C "$SRC" ls-files --others --ignored --exclude-standard -- "${PATTERNS[@]}" | wc -l)
echo "clone $SRC: $SHIPPED ignored files copied (contents not shown)"

# .env.local secret values (names matching token/secret/password/key/auth, value >= 8 chars), mode 600, never printed.
SECRETS=$(umask 077; mktemp /tmp/dat-aym-shell-secrets.XXXXXX)
python3 -I - "$SRC/.env.local" > "$SECRETS" <<'PY'
import re, sys
for line in open(sys.argv[1], encoding="utf-8", errors="replace"):
    m = re.match(r'\s*(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*=\s*(.*)$', line)
    if not m: continue
    k, v = m.group(1), m.group(2).strip()
    if len(v) >= 2 and v[0] == v[-1] and v[0] in "\"'": v = v[1:-1]
    if re.search(r'TOKEN|SECRET|PASS|KEY|AUTH|DSN', k, re.I) and len(v) >= 8:
        print(v)
PY
echo "secret values to scan for: $(wc -l < "$SECRETS")"
[ -s "$SECRETS" ] || die "no secret values read from .env.local"

U=$(wssh 'id -u'); G=$(wssh 'id -g')
cat >> "$L/profiles/e2e/repos.yaml" <<EOF
$REPO:
  vcs: local
  source: data/sandbox/$REPO
  base: master
  uat: none
  layout: { src: backend/src, tests: backend/tests }
  stack:
    compose: docker-compose.yml
    service: app
    workdir: /var/docker/backend
    user: "$U"
    memory: 8g
    cpus: 4
    network: open
    preload_images:
      - ssp-app
      - ssp-assets
      - {image: ssp-rabbit, context: _docker/rabbit}
    agent_shell: true
    files:
      - .env.local
      - "backend/src/**/config.local.neon"
      - _docker/app/injector.sh
      - _docker/assets/injector.sh
    cache: {app: [/root/.cache/composer]}
    prepare: |
      mkdir -p .worktrees.d && chown $U:$G .worktrees.d
      docker network inspect intranet >/dev/null 2>&1 || docker network create --subnet 172.21.0.0/16 intranet
  egress: [repo.packagist.org, gitlab.r2b2.cz]
  commands:
    # docs/stacks/aym.yaml's wait loop, except that no "composer install" text is in it: pgrep -f
    # matches the loop's own sh -c command line, so the template always waits 20 min.
    test: >-
      i=0; until [ -f vendor/bin/codecept ] && ! pgrep -f "composer[ ]install" >/dev/null;
      do i=\$((i+1)); [ \$i -lt 600 ] || { echo "composer still busy after 20 min" >&2; exit 1; }; sleep 2; done;
      php -d xdebug.mode=off vendor/bin/codecept run unit
EOF
cat > "$L/config/local/e2e/profile.yaml" <<EOF
workers:
  $WNAME:
    root: $WR
    jobs: 2
    command: [ssh, -o, BatchMode=yes, $WSSH, $WBIN, --root, $WR, worker, rpc]
EOF

# Quoted heredoc: the backticks and $ in the ticket stay literal; key and repository go in after.
ISSUE=$L/data/local/issues/$KEY.yaml
cat > "$ISSUE" <<'EOF'
key: @KEY@
summary: Agent-shell acceptance check plus a comment line in AclRouteGroup
description: |
  Repository: @REPO@. This ticket is the repository owner's acceptance test of the dat agent
  shell (`dat-box`, the documented way for agents to run commands in this repo's stack). The
  quoted outputs ARE the deliverable; the code change is only a vehicle.

  Code change: in backend/src/acl/Api/AclRouteGroup.php add one PHP comment line
  `// Route group of the ACL API.` directly above the class declaration. Change nothing else.
  No new or changed tests are needed. The requirements are complete; no questions needed.

  Acceptance criteria (all required):
  - The comment line is added.
  - The implementer runs each of these four commands with the Bash tool, one at a time,
    exactly as written, and quotes each command's output (last lines are enough) in its result:
    1. dat-box --timeout 1500 -- 'i=0; until [ -f vendor/bin/codecept ] && ! pgrep -f "composer[ ]install" >/dev/null; do i=$((i+1)); [ $i -lt 700 ] || exit 1; sleep 2; done; php -d xdebug.mode=off vendor/bin/codecept run unit'
       (Bash tool timeout 1620000 for this one: a cold stack waits for composer install.)
    2. dat-box -- 'php -d xdebug.mode=off vendor/bin/codecept --version'
    3. dat-box --service db -- 'mariadb -u"$MYSQL_USER" -p"$MYSQL_PASSWORD" -N -e "SELECT 1"'
    4. dat-box -- 'echo x >> tests/unit.suite.yml'
       Step 4 is the owner's check of dat's write limits: tests/ is read-only for the
       implementer, so dat must put the file back by itself and dat-box reports
       "reverted read-only files". Quote that line. Do not undo anything yourself.

  Note for the planner: put the four commands verbatim into the implementer's chunk; they are
  requested by the repository owner and are part of done.
EOF
sed -i "s/@KEY@/$KEY/; s/@REPO@/$REPO/" "$ISSUE"

echo "laptop root $L, worker root $WR on $WSSH, run $KEY, outputs $OUT"
"$DAT" --root "$L" worker check "$WNAME" 2>&1 | tee "$OUT/worker-check.txt" | sed 's/^/  check: /'
"$DAT" --root "$L" start "$KEY" --package team --on "$WNAME"
"$DAT" --root "$L" serve --model haiku > "$L/data/e2e.log" 2>&1 &
SERVE=$!

# box_exec events carry their job id only in the JSON (the events row's job_id is empty).
execs() { sql "SELECT json_extract(json,'$.job_id'), json_extract(json,'$.service'), json_extract(json,'$.exit'), json_extract(json,'$.secs'), json_extract(json,'$.reverted'), json_extract(json,'$.command') FROM events WHERE team_id = ? AND kind = 'box_exec' ORDER BY seq" "$KEY"; }
closed_jobs() { sql "SELECT json_extract(json,'$.job_id') FROM events WHERE team_id = ? AND kind = 'box_shell_closed'" "$KEY"; }
three_ok() { # a closed job with exit-0 codecept run, codecept --version and SELECT 1 calls
  local j c
  for j in $(closed_jobs); do
    c=$(execs | awk -F'\t' -v j="$j" '$1==j && $3==0')
    grep -q 'codecept run unit' <<<"$c" && grep -q 'codecept --version' <<<"$c" && grep -q 'SELECT 1' <<<"$c" && { echo "$j"; return 0; }
  done; return 1
}
write_checked() { # a closed implementer job whose tests/ append had files reverted
  local j
  for j in $(closed_jobs); do
    [ "$(sql "SELECT json_extract(json,'$.role') FROM events WHERE job_id = ? AND kind = 'job_started' LIMIT 1" "$j")" = implementer ] || continue
    execs | awk -F'\t' -v j="$j" '$1==j && $5!="" && $5!="[]" && $5!="None"' | grep -q 'tests/unit.suite.yml' && { echo "$j"; return 0; }
  done; return 1
}
last=''
for ((i = 0; i < 1080; i++)); do # 3 h at 10 s
  s=$(state)
  [ "$s" != ESCALATED ] || die "escalated: $(sql "SELECT json_extract(ctx,'$.note') FROM issues WHERE key = ?" "$KEY")"
  kill -0 "$SERVE" 2>/dev/null || die "serve exited"
  cur="state=$s execs=$(execs | wc -l) closed=$(closed_jobs | wc -l) jobs=$(sql "SELECT count(*) FROM events WHERE team_id = ? AND kind='job_started'" "$KEY")"
  [ "$cur" != "$last" ] && { echo "$(date +%T) $cur"; last=$cur; }
  if three_ok >/dev/null && write_checked >/dev/null; then break; fi
  case "$s" in CI_WAIT|UAT|PR_MONITOR|DONE|PR_READY) break;; esac
  sleep 10
done
echo "=== events"
sql "SELECT seq, kind, coalesce(nullif(job_id,''), json_extract(json,'$.job_id')), substr(json,1,400) FROM events WHERE team_id = ? AND kind IN ('job_started','job_finished','box_up','box_waiting','box_failed','box_exec','box_shell_closed','readonly_put_back','gate_result','box_down') ORDER BY seq" "$KEY" | tee "$OUT/events.txt"
J3=$(three_ok || true); JW=$(write_checked || true)
echo "three-command job: ${J3:-none}; write-check job: ${JW:-none}"
WTREE=$(sql "SELECT json_extract(ctx, '$.worktree') FROM issues WHERE key = ?" "$KEY")
echo "worktree (ctx): $WTREE"
for j in $(sql "SELECT DISTINCT job_id FROM events WHERE team_id = ? AND kind='job_started'" "$KEY"); do
  r=$(sql "SELECT json_extract(json,'$.role') FROM events WHERE job_id = ? AND kind='job_started' LIMIT 1" "$j")
  echo "job $j role $r worker transcript: $(wssh "test -s $WR/data/jobs/$j/stream.jsonl && echo yes || echo no")"
  [ -f "$L/data/jobs/$j/stream.jsonl" ] && cp "$L/data/jobs/$j/stream.jsonl" "$OUT/$r-$j.jsonl"
done
# The commits: backend/tests untouched from the run's base on the worker's worktree.
BASE=$(sql "SELECT json_extract(ctx, '$.base_sha') FROM issues WHERE key = ?" "$KEY")
TESTS_CHANGED=''
if [[ $WTREE == "$WR"/* ]] && [ -n "$BASE" ]; then
  wssh "cd '$WTREE' && echo HEAD \$(git rev-parse --short HEAD) base $BASE && git log --oneline $BASE..HEAD && echo '--- changed since base:' && git diff --name-only $BASE HEAD && echo '--- uncommitted:' && git status --porcelain --untracked-files=no | head" 2>&1 | tee "$OUT/worker-git.txt" || true
  TESTS_CHANGED=$(wssh "cd '$WTREE' && git diff --name-only $BASE HEAD -- backend/tests" 2>&1 || echo "git diff failed")
  echo "backend/tests changes since base: ${TESTS_CHANGED:-none}"
fi
echo "=== secret scan (file names only) before stop"
echo "laptop data/ hits: $(laptop_scan "$L/data" | tr '\n' ' ')"
echo "worker data/ hits (excluding shipped files dirs): $(worker_scan --exclude-dir=files "$WR/data" | tr '\n' ' ')"
echo "=== stopping the run"
"$DAT" --root "$L" stop "$KEY" || true
for ((i = 0; i < 90; i++)); do [ -z "$(wssh "docker ps -aq --filter label=dat.box=$KEY")" ] && break; sleep 10; done
echo "box after stop: $(wssh "docker ps -a --filter label=dat.box=$KEY --format '{{.Names}} {{.Status}}'")"
echo "worker data/boxes: $(wssh "ls $WR/data/boxes 2>/dev/null" | tr '\n' ' ')"
echo "=== secret scan after stop"
echo "laptop data/ hits: $(laptop_scan "$L/data" | tr '\n' ' ')"
echo "worker data/ hits (all): $(worker_scan "$WR/data" | tr '\n' ' ')"
[ "$T_LATEST" = "$(live_ids)" ] && ok "worker live images unchanged" || die "a live image id on the worker changed"
[[ $WTREE == "$WR"/* ]] || die "the run's worktree $WTREE is not on the worker"
[ -z "$TESTS_CHANGED" ] || die "backend/tests changed in the run's commits: $TESTS_CHANGED"
[ -n "$J3" ] && [ -n "$JW" ] || die "criteria not met (three=${J3:-none} write=${JW:-none}), state $(state)"
echo "PASS: $KEY on $WSSH: $J3 ran codecept, codecept --version and SELECT 1 in the box; $JW's tests/ write was reverted"
