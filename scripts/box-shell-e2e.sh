#!/usr/bin/env bash
# Local agent box shell e2e: this checkout's dat binary on a temp root, the calcstack sandbox as a
# repo `calcshell` with `agent_shell: true`, and one Haiku lead that calls `dat-box`. Proves the
# box comes up, the agent reaches the box through the socket (app service and redis), box_exec
# events are recorded, real box output reaches the transcript, and the shell closes
# (box_shell_closed). Runs Haiku agent jobs on your credentials, so only with DAT_BOX_SHELL_E2E=1.
#
# The temp root (/tmp/dat-shell-e2e-root.*) links this checkout's bundle, has its own config and
# data/state.db and a clone of the calcstack sandbox. Shared with the "app root" (the dat root
# whose data/proxy the one dat-proxy mounts; DAT_APP_ROOT, else read from dat-proxy's /allow
# mount, else this checkout): its data/proxy (linked) and a lock on its data/boxes/<key>.lock.
# The lock is needed when the app's serve is older than 834a8d7 (its reaper then takes box
# networks and egress of other roots; they are labelled with the root since); harmless otherwise.
# The calcstack sandbox and .env are read from this checkout, else from the app root.
# KEEP=1 keeps the temp root.
set -euo pipefail
if [ "${DAT_BOX_SHELL_E2E:-}" != 1 ]; then
  echo "skipped: set DAT_BOX_SHELL_E2E=1 (runs a Haiku agent job on your Claude credentials)"
  exit 0
fi
cd "$(dirname "$0")/.."
ROOT=$PWD
unset DAT_ROOT
export CARGO_HOME=${CARGO_HOME:-/tmp/dat-cargo-home} DAT_PROFILE=e2e
DAT=$ROOT/target/debug/dat
KEY=CALCSH-$(date +%s)
# Set as they are made; the trap copes with any of them still empty.
L='' APP='' SERVE='' LOCK='' LOCKER='' VOLS_BEFORE='' VOLS_READ=''

sql() { python3 -I -c 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); [print(*r, sep="\t") for r in c.execute(sys.argv[2], sys.argv[3:])]' "$L/data/state.db" "$@"; }
die() { echo "FAIL: $*" >&2; exit 1; }
state() { [ -f "$L/data/state.db" ] && sql "SELECT state FROM issues WHERE key = ?" "$KEY"; true; }

cleanup() {
  local rc=$? id v left
  set +e
  [ -n "$SERVE" ] && { kill "$SERVE" 2>/dev/null; wait "$SERVE" 2>/dev/null; }
  if [ -n "$L" ]; then
    "$DAT" --root "$L" stack down "$KEY" >/dev/null 2>&1
    id=$(cat "$L/data/root-id" 2>/dev/null)
    [ -n "$id" ] && docker ps -aq --filter "label=dat.root-id=$id" | xargs -r docker rm -f >/dev/null
  fi
  docker ps -aq --filter "label=dat.box=$KEY" | xargs -r docker rm -f >/dev/null
  docker ps -aq --filter "label=dat.egress=$KEY" | xargs -r docker rm -f >/dev/null
  for v in $(docker network ls -q --filter "label=dat.box=$KEY"); do
    docker network disconnect -f "$v" dat-proxy >/dev/null 2>&1
    docker network rm "$v" >/dev/null 2>&1
  done
  # Only cache volumes this run made (the list before it was read).
  if [ -n "$VOLS_READ" ]; then
    for v in $(docker volume ls -q --filter name=dat-boxcache-calcshell); do
      grep -qxF "$v" <<<"$VOLS_BEFORE" || docker volume rm "$v" >/dev/null
    done
  fi
  [ -n "$APP" ] && rm -f "$APP/data/proxy/allow/$KEY"* 2>/dev/null
  [ -n "$LOCKER" ] && kill "$LOCKER" 2>/dev/null
  [ -n "$LOCK" ] && rm -f "$LOCK"
  if [ -n "$L" ]; then
    if [ "${KEEP:-}" = 1 ]; then echo "kept root $L"
    else
      if [ "$rc" != 0 ]; then # the logs outlive the root, readable only by you
        mkdir -m 700 "/tmp/dat-shell-e2e-$KEY"
        cp -r "$L/data/e2e.log" "$L/data/jobs" "/tmp/dat-shell-e2e-$KEY/" 2>/dev/null
        echo "logs: /tmp/dat-shell-e2e-$KEY"
      fi
      rm -rf "$L"
    fi
  fi
  left=$(docker ps -aq --filter "label=dat.box=$KEY")$(docker network ls -q --filter "label=dat.box=$KEY")
  if [ -n "$left" ]; then echo "cleanup: leftovers of $KEY remain: $left" >&2; rc=1
  else echo "cleanup: nothing of $KEY left"; fi
  exit "$rc"
}
trap cleanup EXIT

cargo build -q -p dat

# The app root: whose data/proxy the shared dat-proxy mounts (…/data/proxy/allow).
APP=${DAT_APP_ROOT:-}
if [ -z "$APP" ]; then
  m=$(docker inspect -f '{{range .Mounts}}{{if eq .Destination "/allow"}}{{.Source}}{{end}}{{end}}' dat-proxy 2>/dev/null || true)
  [ -n "$m" ] && APP=$(dirname "$(dirname "$(dirname "$m")")")
fi
APP=${APP:-$ROOT}
[ -d "$APP/data" ] || die "app root $APP has no data/ (set DAT_APP_ROOT)"

# Preconditions.
SANDBOX=$ROOT/data/sandbox/calcstack
[ -d "$SANDBOX/.git" ] || SANDBOX=$APP/data/sandbox/calcstack
[ -d "$SANDBOX/.git" ] || die "missing data/sandbox/calcstack: recreate it as in .claude/skills/dat-sandbox-e2e/SKILL.md (Stack box, step 1)"
ENV_FILE=$ROOT/.env
[ -f "$ENV_FILE" ] || ENV_FILE=$APP/.env
grep -q '^CLAUDE_TOKEN_' "$ENV_FILE" 2>/dev/null || die "no CLAUDE_TOKEN_* in $ENV_FILE"
docker info --format '{{json .Runtimes}}' | grep -q sysbox-runc || die "Sysbox is needed for the calcstack box"
VOLS_BEFORE=$(docker volume ls -q --filter name=dat-boxcache-calcshell) && VOLS_READ=1

L=$(mktemp -d /tmp/dat-shell-e2e-root.XXXXXX)
opts=$(findmnt -no OPTIONS --target "$L")
[[ $opts == *nosuid* && $opts == *nodev* ]] || die "$L must be on a nosuid,nodev mount (TMPDIR)"

# The temp root: this checkout's bundle (read-only links), a copy of e2e's repos.yaml with
# `calcshell`, the .env linked (no token copy), and a clone of the calcstack sandbox.
for d in prompts schemas packages images; do ln -s "$ROOT/$d" "$L/$d"; done
mkdir -p "$L/profiles/e2e" "$L/config/local/e2e" "$L/data/local/issues" "$L/data/sandbox"
for p in "$ROOT"/profiles/*; do [ "${p##*/}" = e2e ] || ln -s "$p" "$L/profiles/"; done
for f in "$ROOT"/profiles/e2e/*; do [ "${f##*/}" = repos.yaml ] || ln -s "$f" "$L/profiles/e2e/"; done
cp "$ROOT/profiles/e2e/repos.yaml" "$L/profiles/e2e/repos.yaml"
cat >> "$L/profiles/e2e/repos.yaml" <<'EOF'
calcshell:
  vcs: local
  source: data/sandbox/calcshell
  base: master
  commands: { test: "node --test" }
  stack: { compose: docker-compose.yml, service: app, network: open, agent_shell: true }
EOF
ln -s "$ENV_FILE" "$L/.env"
cp "$ROOT/config/agents.yaml" "$L/config/agents.yaml"
echo e2e > "$L/config/active_profile"
git clone -q "$SANDBOX" "$L/data/sandbox/calcshell"
git -C "$L/data/sandbox/calcshell" config user.name "dat shell e2e"
git -C "$L/data/sandbox/calcshell" config user.email shell-e2e@example.invalid
# One Docker serves all roots, so the one dat-proxy must see this root's allowlists.
ln -s "$APP/data/proxy" "$L/data/proxy"

ISSUE=$L/data/local/issues/$KEY.yaml
printf 'key: %s\n' "$KEY" > "$ISSUE"
cat >> "$ISSUE" <<'EOF'
summary: Add sub to calcshell
description: |
  Repository: calcshell. In test.js, next to `add`, add `sub` with its own node:test case.
  Keep the existing tests. The requirements are complete; no questions needed.

  Implementation notes (for whoever writes the code; refining/planning needs no checks):
  this repo has a project stack reachable with the `dat-box` command. Before editing, run these
  three commands with the Bash tool, one at a time, and quote each output in your result:
  1. dat-box -- 'echo hello-from-box && node --version && hostname'
  2. dat-box --service redis -- 'redis-cli ping'
  3. dat-box -- 'node --test'
  After adding `sub`, run `dat-box -- 'node --test'` again.
EOF

# Guard against an older serve of the app root reaping the box (see the header). The holder
# lets go once this script is gone, even after a SIGKILL.
LOCK=$APP/data/boxes/$KEY.lock
mkdir -p "$APP/data/boxes"
( flock -n 9 || exit 1; while kill -0 $$ 2>/dev/null; do sleep 5 9>&-; done ) 9>"$LOCK" &
LOCKER=$!
sleep 0.5
! flock -n "$LOCK" true || die "could not hold $LOCK"

echo "root $L, app root $APP, run $KEY, dat $DAT"
"$DAT" --root "$L" start "$KEY" --package opus-light
"$DAT" --root "$L" serve --model haiku > "$L/data/e2e.log" 2>&1 &
SERVE=$!

execs() { sql "SELECT json_extract(json,'$.service'), json_extract(json,'$.exit'), json_extract(json,'$.command') FROM events WHERE team_id = ? AND kind = 'box_exec' ORDER BY seq" "$KEY"; }
for ((i = 0; i < 1500; i++)); do
  s=$(state)
  [ "$s" != ESCALATED ] || die "escalated: $(sql "SELECT json_extract(ctx,'$.note') FROM issues WHERE key = ?" "$KEY")"
  [ "$(execs | wc -l)" -ge 3 ] && break
  kill -0 "$SERVE" 2>/dev/null || die "serve exited; see $L/data/e2e.log"
  sleep 2
done
echo "--- box_exec events (service, exit, command):"; execs
[ "$(execs | wc -l)" -ge 3 ] || die "fewer than 3 box_exec events (state $(state))"
JOB=$(sql "SELECT json_extract(json,'$.job_id') FROM events WHERE team_id = ? AND kind = 'box_exec' LIMIT 1" "$KEY")
for ((i = 0; i < 600; i++)); do
  [ -n "$(sql "SELECT 1 FROM events WHERE job_id = ? AND kind = 'job_finished'" "$JOB")" ] && break; sleep 2
done
echo "--- other events:"; sql "SELECT kind, substr(json,1,200) FROM events WHERE team_id = ? AND kind IN ('box_up','box_shell_closed','box_failed','job_finished') ORDER BY seq" "$KEY"
T=$L/data/jobs/$JOB/stream.jsonl
[ -f "$T" ] || die "no transcript $T"
grep -q 'hello-from-box' "$T" || die "box output hello-from-box not in transcript"
grep -q 'PONG' "$T" || die "redis PONG not in transcript"
grep -Eq 'pass [1-9]' "$T" || die "node --test pass count not in transcript"
execs | awk -F'\t' '$2 != 0 {bad=1} END {exit bad}' || die "a box_exec exited non-zero"
[ -n "$(sql "SELECT 1 FROM events WHERE team_id = ? AND kind = 'box_up'" "$KEY")" ] || die "no box_up"
[ -n "$(sql "SELECT 1 FROM events WHERE team_id = ? AND kind = 'box_shell_closed'" "$KEY")" ] || die "no box_shell_closed"
echo "PASS: $KEY lead $JOB ran 3 dat-box calls in the box (app + redis), output reached the agent, events recorded"
"$DAT" --root "$L" stop "$KEY" || true
