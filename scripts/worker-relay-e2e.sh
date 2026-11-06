#!/usr/bin/env bash
# Relay e2e for paired workers (relay spec §12; plan R1c Task 7): the loopback e2e of
# scripts/worker-loopback-e2e.sh, with the worker reached through a real dat-relay on loopback
# instead of `dat worker rpc`. The worker root W runs `dat worker daemon` and `dat worker
# connector serve` (relay room only); the laptop root L pairs with it (`dat worker pair` there,
# confirmed with `y`; `dat worker add w --pair -` here). A calcstack issue-track run on worker
# `w`, with three faults during the lead's job: dat-relay is killed and restarted on the same
# port, then the connector, then the daemon is killed (the job is redone from its checkpoint).
# Then a calcshell run whose lead calls `dat-box -- echo ok`: its box_exec event must reach the
# laptop. `dat worker status w --json` must say `"via":"relay"`. Runs Haiku agent jobs on your
# credentials.
#
# RELAY_DROP_EVERY=<s>: instead of the three faults, dat-relay is killed and restarted every <s>
# seconds for the whole run (spec §12 "a relay that drops every connection every N seconds"),
# and after the issue track (to its PR) the PR review track runs on the same worker, as
# scripts/worker-review-loopback-e2e.sh drives it, to DONE.
#
# RELAY_TOKENS=1: the hosted relay. dat-org runs on loopback too (a throwaway database, its relay
# service key and an org `e2e` made by `dat-org admin --create create-org`); the laptop links to it
# with `dat org login`, mints a machine token for the worker (`dat org token create --machine`),
# `relay init --token-file` stores it, and dat-relay runs in admission mode (--admission-url, no
# --allow-room). After the faults (and the box shell), acceptance 7 of the R3 plan: the token is
# revoked, within 90 s `dat worker connector relay show` on the worker prints `closed 4411`, a new
# machine token goes in with `relay token --token-file`, the connector is restarted, and `dat worker
# status w --json` says "via":"relay" again over the same room and pairing. Combined with
# RELAY_DROP_EVERY the relay runs in admission mode too, but acceptance 7 is skipped (that mode
# ends at the review track). Needs python3 for a free port and an HTTP probe.
#
# Both roots are temporary (under /tmp), and so are the relay's port and every process this
# script starts (killed by the trap; no systemd unit is installed or touched: `relay init` and `relay token`
# restart only a connector unit whose ExecStart names their root, never a real worker's). This checkout's
# data/ and any `dat serve` on it are left alone, except for two shared things, as in the
# loopback e2e: the one `dat-proxy` reads allowlists from this checkout's data/proxy (both roots
# link to it, spec §11a), and a lock on data/boxes/<key>.lock here keeps an older serve of this
# checkout from reaping the run's box. No images/ in L: the laptop judges no worker images
# (worker::stale), and the worker shares this machine's Docker. (Plan decision 10's loopback
# `dat worker setup` is not run: on this machine it would enable the user's own
# dat-worker.service and retag the shared images.)
set -euo pipefail
if [ "${DAT_WORKER_E2E:-}" != 1 ]; then
  echo "skipped: set DAT_WORKER_E2E=1 (runs Haiku agent jobs on your Claude credentials)"
  exit 0
fi
cd "$(dirname "$0")/.."
ROOT=$PWD
unset DAT_ROOT
export CARGO_HOME=${CARGO_HOME:-/tmp/dat-cargo-home} DAT_PROFILE=e2e
DAT=$ROOT/target/debug/dat
RELAY_BIN=$ROOT/target/debug/dat-relay
ORG_BIN=$ROOT/target/debug/dat-org
HOSTED=${RELAY_TOKENS:-}
[ -z "$HOSTED" ] || [ "$HOSTED" = 1 ] || { echo "RELAY_TOKENS must be 1 when set" >&2; exit 2; }
DROP=${RELAY_DROP_EVERY:-}
[ -z "$DROP" ] || [[ $DROP =~ ^[1-9][0-9]*$ ]] || { echo "RELAY_DROP_EVERY must be a number of seconds" >&2; exit 2; }
KEY=CALCR-$(date +%s)
KEY2=CALCRSH-$(date +%s)
RKEY=calc-pr1
LOCK=$ROOT/data/boxes/$KEY.lock
LOCK2=$ROOT/data/boxes/$KEY2.lock
# Set as they are made; the trap below copes with any of them still empty.
L='' W='' T='' SRC='' SERVE='' LOCKER='' TOKENS='' VOLS_BEFORE='' VOLS_READ='' CONNECTOR='' DROPPER='' PAIRP='' ADDP='' PORT='' ROOM='' OPORT=''

sql() { python3 -c 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); [print(*r, sep="\t") for r in c.execute(sys.argv[2], sys.argv[3:])]; c.commit()' "$L/data/state.db" "$@"; }
die() { echo "FAIL: $*" >&2; exit 1; }
state_of() { [ -f "$L/data/state.db" ] && sql "SELECT state FROM issues WHERE key = ?" "$1"; true; }
state() { state_of "$KEY"; }
# Every wait gives up at once when a run escalates, with its note.
not_escalated() {
  local k
  for k in "$KEY" "$KEY2" "$RKEY"; do
    [ "$(state_of "$k")" != ESCALATED ] || die "$k escalated: $(sql "SELECT json_extract(ctx, '$.note') FROM issues WHERE key = ?" "$k")"
  done
}
wait_for() { # <what> <seconds> <command…>
  local what=$1 secs=$2; shift 2
  for ((i = 0; i < secs; i++)); do not_escalated; "$@" && return 0; sleep 1; done
  die "timed out after ${secs}s waiting for $what (state $(state))"
}
# A pid from a pid file, only if that process runs on <root> (its command line names it): a
# stale file whose pid was reused by something else is never signalled.
pid_on() { # <pid file> <root>
  local p; p=$(cat "$1" 2>/dev/null) || return 1
  [[ $p =~ ^[0-9]+$ ]] && { tr '\0' '\n' < "/proc/$p/cmdline"; } 2>/dev/null | grep -qxF -- "$2" && echo "$p"
}
live_pid() { pid_on "$@" || die "$1 names no live process of $2; nothing killed"; }
# A pid this script started, only while it still runs <word> (its command line names it).
ours() { # <pid> <word>
  [[ ${1:-} =~ ^[0-9]+$ ]] && { tr '\0' '\n' < "/proc/$1/cmdline"; } 2>/dev/null | grep -qxF -- "$2"
}
root_ids() { local f; for f in "$L/data/root-id" "$W/data/root-id"; do [ -s "$f" ] && { cat "$f"; echo; }; done; true; }
leftovers() { # containers of this run's roots or keys
  local k
  { for id in $(root_ids); do docker ps -aq --filter "label=dat.root-id=$id"; done
    for k in "$KEY" "$KEY2"; do docker ps -aq --filter "label=dat.box=$k"; docker ps -aq --filter "label=dat.egress=$k"; done; } | sort -u
}

cleanup() {
  local rc=$? p f
  set +e
  [ -n "$TOKENS" ] && rm -f "$TOKENS"
  [ -n "$SERVE" ] && { kill "$SERVE" 2>/dev/null; wait "$SERVE" 2>/dev/null; }
  [ -n "$DROPPER" ] && { kill "$DROPPER" 2>/dev/null; wait "$DROPPER" 2>/dev/null; }
  for p in "$PAIRP" "$ADDP"; do [ -n "$p" ] && kill "$p" 2>/dev/null; done
  [ -n "$T" ] && ours "$(cat "$T/relay.pid" 2>/dev/null)" "$RELAY_BIN" && kill "$(cat "$T/relay.pid")"
  [ -n "$T" ] && ours "$(cat "$T/org.pid" 2>/dev/null)" "$ORG_BIN" && kill "$(cat "$T/org.pid")"
  [ -n "$CONNECTOR" ] && ours "$CONNECTOR" "$W" && kill "$CONNECTOR"
  if [ -n "$W" ]; then
    f=$W/data/worker/daemon.pid
    if [ -e "$f" ]; then
      if p=$(pid_on "$f" "$W"); then kill "$p" 2>/dev/null
      elif [ -n "$(cat "$f" 2>/dev/null)" ] && [ -d "/proc/$(cat "$f")" ]; then
        echo "cleanup: $f names a process not on $W; not killed" >&2; rc=1
      fi
    fi
    sleep 1
    p=$(pid_on "$f" "$W") && kill -KILL "$p" 2>/dev/null
  fi
  { exec 3>&-; } 2>/dev/null
  if [ "${KEEP:-}" = 1 ]; then
    echo "kept: laptop root $L, worker root $W, runs $KEY and $KEY2 (locks held by pid $LOCKER until this shell's pid $$ is gone)"
    return
  fi
  if [ "$rc" != 0 ] && [ -n "$W" ]; then # the logs outlive the roots, readable only by you
    mkdir -p "/tmp/dat-relay-e2e-$KEY" && chmod 700 "/tmp/dat-relay-e2e-$KEY"
    cp "$L/data/e2e-worker.log" "$W/data/worker/daemon.log" "$T/relay.log" "$T/connector.log" "$T/pair.out" "$T/add.out" \
      "/tmp/dat-relay-e2e-$KEY/" 2>/dev/null
    echo "logs: /tmp/dat-relay-e2e-$KEY"
  fi
  local ids c k n; ids=$(root_ids)
  for c in $(leftovers); do # a box's allowlist is named by its label; it lives in this checkout
    k=$(docker inspect -f '{{index .Config.Labels "dat.proxykey"}}' "$c" 2>/dev/null)
    [[ $k =~ ^box-[0-9a-f]+$ ]] && rm -f "$ROOT/data/proxy/allow/$k"
  done
  leftovers | xargs -r docker rm -f >/dev/null 2>&1
  for n in $(docker network ls -q --filter "label=dat.box=$KEY") $(docker network ls -q --filter "label=dat.box=$KEY2"); do
    docker network disconnect -f "$n" dat-proxy >/dev/null 2>&1
    docker network rm "$n" >/dev/null 2>&1
  done
  # Only cache volumes this run made (the list before it was read).
  [ -n "$VOLS_READ" ] && comm -13 <(echo "$VOLS_BEFORE" | sort) <(docker volume ls -q --filter name=dat-boxcache-calcs | sort) \
    | xargs -r docker volume rm >/dev/null 2>&1
  [ -n "$LOCKER" ] && kill "$LOCKER" 2>/dev/null
  rm -f "$LOCK" "$LOCK2"
  [ -n "$L" ] && rm -rf "$L"
  [ -n "$W" ] && rm -rf "$W"
  [ -n "$T" ] && rm -rf "$T"
  local left=""
  for id in $ids; do left+=$(docker ps -aq --filter "label=dat.root-id=$id"); done
  for k in "$KEY" "$KEY2"; do left+=$(docker ps -aq --filter "label=dat.box=$k")$(docker network ls -q --filter "label=dat.box=$k"); done
  if [ -n "$left" ]; then echo "cleanup: leftovers of $KEY or $KEY2 remain: $left" >&2; rc=1
  else echo "cleanup: no containers, boxes or networks of $KEY, $KEY2 or their roots remain"; fi
  exit "$rc"
}
trap cleanup EXIT

if [ -n "$HOSTED" ]; then cargo build -q -p dat -p dat-relay -p dat-org; else cargo build -q -p dat -p dat-relay; fi
L=$(mktemp -d /tmp/dat-laptop.XXXXXX)
W=$(mktemp -d /tmp/dat-worker.XXXXXX)
T=$(mktemp -d /tmp/dat-relay-e2e.XXXXXX)
SRC=$L/data/sandbox/calcstack
VOLS_BEFORE=$(docker volume ls -q --filter name=dat-boxcache-calcs) && VOLS_READ=1

# Preconditions (see the dat-sandbox-e2e skill for recreating the calcstack sandbox).
[ -d "$ROOT/data/sandbox/calcstack/.git" ] || die "missing data/sandbox/calcstack: recreate it as in .claude/skills/dat-sandbox-e2e/SKILL.md (Stack box, step 1)"
docker info --format '{{json .Runtimes}}' | grep -q sysbox-runc || die "Sysbox is needed for the calcstack box"
for d in "$L" "$W"; do
  opts=$(findmnt -no OPTIONS --target "$d")
  [[ $opts == *nosuid* && $opts == *nodev* ]] || die "$d must be on a nosuid,nodev mount (TMPDIR)"
done
grep -q '^CLAUDE_TOKEN_' "$ROOT/.env" 2>/dev/null || die "no CLAUDE_TOKEN_* in $ROOT/.env"

# Guard against an older serve of this checkout reaping the box (see the header). The holder
# lets go once this script is gone, even after a SIGKILL.
mkdir -p "$ROOT/data/boxes"
( flock -n 9 && flock -n 8 || exit 1; while kill -0 $$ 2>/dev/null; do sleep 5 9>&- 8>&-; done ) 9>"$LOCK" 8>"$LOCK2" &
LOCKER=$!
sleep 0.5
! flock -n "$LOCK" true || die "could not hold $LOCK"
! flock -n "$LOCK2" true || die "could not hold $LOCK2"

# The laptop root, as in the loopback e2e: this checkout's bundle (read-only links), its .env
# (linked, so no token copy), and a clone of the calcstack sandbox. The e2e repos.yaml is a copy
# with `calcshell` (calcstack with `agent_shell: true`) and `calc` (the review track's sandbox).
for d in prompts schemas packages; do ln -s "$ROOT/$d" "$L/$d"; done
mkdir -p "$L/profiles/e2e"
for p in "$ROOT"/profiles/*; do [ "${p##*/}" = e2e ] || ln -s "$p" "$L/profiles/"; done
for f in "$ROOT"/profiles/e2e/*; do [ "${f##*/}" = repos.yaml ] || ln -s "$f" "$L/profiles/e2e/"; done
cp "$ROOT/profiles/e2e/repos.yaml" "$L/profiles/e2e/repos.yaml"
cat >> "$L/profiles/e2e/repos.yaml" <<'EOF'
calcshell:
  vcs: local
  source: data/sandbox/calcstack
  base: master
  commands: { test: "node --test" }
  stack: { compose: docker-compose.yml, service: app, agent_shell: true }
calc:
  vcs: local
  source: data/sandbox/calc
  base: master
EOF
ln -s "$ROOT/.env" "$L/.env"
mkdir -p "$L/config/local/e2e" "$L/data/local/issues" "$L/data/local/prs/calc" "$L/data/sandbox"
cp "$ROOT/config/agents.yaml" "$L/config/agents.yaml"
echo e2e > "$L/config/active_profile"
git clone -q "$ROOT/data/sandbox/calcstack" "$SRC"
# The run's commits carry the laptop checkout's identity, on the worker too (spec §11a).
git -C "$SRC" config user.name "dat relay e2e"
git -C "$SRC" config user.email relay-e2e@example.invalid
# One Docker serves all roots, so the one dat-proxy must see every root's allowlists (spec §11a).
ln -s "$ROOT/data/proxy" "$L/data/proxy"
mkdir -p "$W/data"
ln -s "$ROOT/data/proxy" "$W/data/proxy"

# The relay: a free loopback port, a room made by the worker, and only that room allowed (RELAY_TOKENS=1:
# admitted by the worker's machine token from a dat-org on loopback instead).
free_port() { python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])'; }
PORT=$(free_port)
if [ -n "$HOSTED" ]; then
  OPORT=$(free_port)
  "$ORG_BIN" admin relay-key "$T/relay.key"
  "$ORG_BIN" serve --listen "127.0.0.1:$OPORT" --db "$T/org.db" --relay-key-file "$T/relay.key" >> "$T/org.log" 2>&1 &
  echo $! > "$T/org.pid"
  # --create: serve may not have opened the database yet. The first admin's token goes to a 0600 file.
  ( umask 077; "$ORG_BIN" admin --db "$T/org.db" --create create-org e2e --handle admin | awk '$1 == "token" {print $2}' > "$T/admin.token" )
  [ -s "$T/admin.token" ] || die "dat-org admin create-org printed no token"
  org_answers() { python3 -c 'import sys, urllib.request, urllib.error
try: urllib.request.urlopen(sys.argv[1], timeout=2)
except urllib.error.HTTPError: pass' "http://127.0.0.1:$OPORT/v1/whoami" 2>/dev/null; }
  wait_for "dat-org to answer on 127.0.0.1:$OPORT" 30 org_answers
  "$DAT" --root "$L" org login --url "http://127.0.0.1:$OPORT" --token-file "$T/admin.token"
  WID=$("$DAT" --root "$L" org token create --handle w --machine --out "$T/w.token" | awk '$1 == "id" {print $2}')
  [ -n "$WID" ] || die "dat org token create printed no id"
  ROOM=$("$DAT" --root "$W" worker connector relay init "ws://127.0.0.1:$PORT" --token-file "$T/w.token" | awk '$1 == "room" {print $2}')
else
  ROOM=$("$DAT" --root "$W" worker connector relay init "ws://127.0.0.1:$PORT" | awk '$1 == "room" {print $2}')
fi
[ -n "$ROOM" ] || die "relay init printed no room"
relay_up() { # starts dat-relay on $PORT; its pid goes to $T/relay.pid
  if [ -n "$HOSTED" ]; then
    "$RELAY_BIN" serve --listen "127.0.0.1:$PORT" --admission-url "http://127.0.0.1:$OPORT/v1/relay/admission" \
      --admission-key-file "$T/relay.key" --state-dir "$T/relay-state" >> "$T/relay.log" 2>&1 &
  else
    "$RELAY_BIN" serve --listen "127.0.0.1:$PORT" --allow-room "$ROOM" >> "$T/relay.log" 2>&1 &
  fi
  echo $! > "$T/relay.pid"
}
relay_down() {
  local p; p=$(cat "$T/relay.pid" 2>/dev/null) || return 0
  ours "$p" "$RELAY_BIN" || return 0
  kill "$p"
  while kill -0 "$p" 2>/dev/null; do sleep 0.1; done
}
relay_event() { python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["relay"]["event"])' "$W/data/worker/connector-state.json" 2>/dev/null; }
registered() { [ "$(relay_event)" = connected ]; }
relay_up
# The worker: its daemon and its connector, in the background (never a systemd unit).
daemon_up() { "$DAT" --root "$W" worker daemon >> "$T/daemon.out" 2>&1 & }
daemon_up
connector_up() { "$DAT" --root "$W" worker connector serve >> "$T/connector.log" 2>&1 & CONNECTOR=$!; }
connector_up
wait_for "the connector to register room $ROOM" 30 registered

# Pairing. The fifo is open read-write here, so neither side blocks in open() (review M9).
mkfifo "$T/answer"
exec 3<>"$T/answer"
"$DAT" --root "$W" worker pair --json <&3 > "$T/pair.out" 2>&1 &
PAIRP=$!
has_line() { [ -n "$(grep -m1 -- "$2" "$1" 2>/dev/null)" ]; }
wait_for "the pairing code" 30 has_line "$T/pair.out" '"code"'
CODE=$(python3 -c '
import json, sys
for l in open(sys.argv[1]):
    try:
        print(json.loads(l)["code"]); break
    except (ValueError, KeyError, TypeError):
        pass
' "$T/pair.out")
[ -n "$CODE" ] || die "no code in $T/pair.out"
printf '%s\n' "$CODE" | "$DAT" --root "$L" worker add w --pair - --json > "$T/add.out" 2>&1 &
ADDP=$!
wait_for "the owner's prompt for the laptop's attempt" 60 has_line "$T/pair.out" '"pending"'
echo y >&3
wait "$PAIRP" || die "dat worker pair failed: $(cat "$T/pair.out")"
PAIRP=''
wait "$ADDP" || die "dat worker add --pair failed: $(cat "$T/add.out")"
ADDP=''
has_line "$T/pair.out" '"paired"' || die "no paired line: $(cat "$T/pair.out")"
grep '"done"' "$T/add.out" | grep -q '"ok":true' || die "dat worker add --pair did not succeed: $(cat "$T/add.out")"
exec 3>&-
via() { "$DAT" --root "$L" worker status w --json | python3 -c 'import json,sys; print([s for s in json.load(sys.stdin) if s["name"] == "w"][0].get("via"))'; }
[ "$(via)" = relay ] || die "dat worker status w --json: via $(via), not relay"
echo "paired: worker w through relay room $ROOM on 127.0.0.1:$PORT (via relay)"

if [ -n "$DROP" ]; then
  relay_down
  # The dropper owns the relay from here: it runs one, kills it every $DROP s, and starts it again.
  ( trap 'kill $! 2>/dev/null; relay_down; exit 0' TERM
    while :; do relay_up; sleep "$DROP" & wait $!; relay_down; done ) &
  DROPPER=$!
  echo "dropping every relay connection every $DROP s"
fi

# Many small steps keep the lead's job running long enough for the faults.
cat > "$L/data/local/issues/$KEY.yaml" <<EOF
key: $KEY
summary: Add sub, mul and div to calcstack
description: |
  Repository: calcstack. In test.js, next to \`add\`, add \`sub\`, \`mul\` and \`div\` (div throws
  on a zero divisor), each with its own node:test case. Keep the existing tests. Work in small
  steps: read test.js, add one function and its test, run \`node --check test.js\`, then the next.
EOF

echo "laptop root $L, worker root $W, run $KEY"
"$DAT" --root "$L" start "$KEY" --package opus-light --on w
"$DAT" --root "$L" serve --model haiku > "$L/data/e2e-worker.log" 2>&1 &
SERVE=$!

DAEMON_PID=$W/data/worker/daemon.pid
started_jobs() { sql "SELECT job_id FROM events WHERE team_id = ? AND kind = 'job_started' ORDER BY seq" "$KEY"; }
lead_job() { sql "SELECT job_id FROM events WHERE team_id = ? AND kind = 'job_started' AND json_extract(json, '$.role') = 'lead' ORDER BY seq" "$KEY" | head -1; }
lead_started() { [ -n "$(lead_job)" ]; }
count() { { wc -l < "$1"; } 2>/dev/null || echo 0; }
lines() { count "$W/data/jobs/$1/stream.jsonl"; }
laptop_lines() { count "$L/data/jobs/$1/stream.jsonl"; }
lines_on_worker() { [ "$(lines "$1")" -ge "$2" ]; }
running() { [ -z "$(sql "SELECT 1 FROM events WHERE job_id = ? AND kind = 'job_finished'" "$1")" ]; }
finished() { [ -n "$(sql "SELECT 1 FROM events WHERE job_id = ? AND kind = 'job_finished' AND json_extract(json, '$.error') IS ?2" "$1" "$2")" ]; }
# <laptop file> <worker file> [-q] [-d]: the two match, or differ by one line (the documented edge
# of a kill between a line's write and its delivery: spec §4.3 applies events once per seq), and
# the laptop's copy has no line twice (-d: a redo may repeat a line of the first try).
same_lines() {
  python3 - "$@" <<'PY'
import sys
a, b = (open(p).read().splitlines() for p in sys.argv[1:3])
dups = len(a) - len(set(a))
long, short = (a, b) if len(a) > len(b) else (b, a)
ok = a == b or (len(long) == len(short) + 1 and any(long[:i] + long[i + 1:] == short for i in range(len(long))))
if "-q" not in sys.argv[3:]:
    print(f"laptop {len(a)} lines, worker {len(b)}, duplicate lines on the laptop {dups}")
sys.exit(0 if ok and (dups == 0 or "-d" in sys.argv[3:]) else 1)
PY
}
same_transcript() { same_lines "$L/data/jobs/$1/stream.jsonl" "$W/data/jobs/$1/stream.jsonl" "${@:2}"; }
# <what>: the lead's job goes on after a fault (more laptop lines than at the fault), and the
# laptop's transcript catches up with the worker's without a duplicate.
carried_on() {
  local what=$1 at; at=$(laptop_lines "$JOB")
  grew() { [ "$(laptop_lines "$JOB")" -gt "$at" ]; }
  wait_for "the laptop's transcript of $JOB to grow past $at lines after $what" 300 grew
  caught_up() { same_transcript "$JOB" -q; }
  wait_for "the laptop's transcript of $JOB to catch up with the worker's after $what" 120 caught_up
  out=$(same_transcript "$JOB") || die "the transcripts of $JOB differ after $what: $out"
  echo "after $what: $out"
}

wait_for "the lead's job" 900 lead_started
JOB=$(lead_job)
if [ -z "$DROP" ]; then
  # Fault 1: dat-relay dies mid-job and comes back on the same port.
  wait_for "3 stream lines of $JOB on the worker" 300 lines_on_worker "$JOB" 3
  running "$JOB" || die "$JOB finished before the relay could be killed; rerun"
  relay_down
  echo "killed dat-relay during $JOB at $(laptop_lines "$JOB") laptop lines"
  sleep 2
  relay_up
  wait_for "the connector to register again" 60 registered
  carried_on "the relay restart"

  # Fault 2: the connector dies mid-job and comes back.
  running "$JOB" || die "$JOB finished before the connector could be killed; rerun"
  ours "$CONNECTOR" "$W" || die "the connector (pid $CONNECTOR) is not running"
  kill "$CONNECTOR"
  wait "$CONNECTOR" 2>/dev/null || true
  echo "killed the connector during $JOB at $(laptop_lines "$JOB") laptop lines"
  connector_up
  wait_for "the new connector to register" 60 registered
  carried_on "the connector restart"
  # The redo below appends to both files: keep this part to check it survives unchanged.
  cp "$L/data/jobs/$JOB/stream.jsonl" "$L/fault1-laptop.jsonl"
  cp "$W/data/jobs/$JOB/stream.jsonl" "$L/fault1-worker.jsonl"

  # Fault 3: the daemon dies mid-job; started again, the job is redone from its checkpoint. A
  # marker file in the worktree must be gone when it restarts.
  running "$JOB" || die "$JOB finished before the daemon could be killed; rerun"
  WT=$(sql "SELECT json_extract(ctx, '$.worktree') FROM issues WHERE key = ?" "$KEY")
  [[ $WT == "$W"/data/worktrees/* ]] || die "the run's worktree $WT is not on the worker"
  CHECKPOINT=$(git -C "$WT" rev-parse HEAD)
  : > "$WT/.dat-e2e-checkpoint-marker"
  DAEMON=$(live_pid "$DAEMON_PID" "$W")
  kill -9 "$DAEMON"
  echo "killed the daemon (pid $DAEMON) during $JOB; worktree HEAD $CHECKPOINT"
  daemon_up
  wait_for "$JOB to finish with 'worker restarted'" 300 finished "$JOB" "worker restarted"
  started_again() { [ "$(started_jobs | grep -c "^$JOB\$")" -ge 2 ]; }
  wait_for "$JOB to be started again" 120 started_again
  [ ! -e "$WT/.dat-e2e-checkpoint-marker" ] || die "the redo of $JOB did not reset the worktree"
  [ "$(git -C "$WT" rev-parse HEAD)" = "$CHECKPOINT" ] || die "the redo of $JOB did not start from $CHECKPOINT"
  echo "redo of $JOB started from $CHECKPOINT with the worktree reset (marker gone)"
fi

# The run reaches the PR on the laptop.
reached_pr() { case "$(state)" in CI_WAIT|UAT|PR_READY|PR_MONITOR|DONE) return 0;; *) return 1;; esac; }
wait_for "the PR" 2400 reached_pr
echo "state: $(state)"

[ -n "$(sql "SELECT 1 FROM events WHERE team_id = ? AND kind = 'box_up'" "$KEY")" ] || die "no box_up: the gates did not run in a box"
SYNCED=$(sql "SELECT json_extract(ctx, '$.synced_sha') FROM issues WHERE key = ?" "$KEY")
[ "$(git -C "$SRC" rev-parse "refs/dat/run/$KEY")" = "$SYNCED" ] || die "refs/dat/run/$KEY is not ctx.synced_sha"
[ "$(git -C "$SRC" rev-parse "refs/heads/e2e-$KEY")" = "$SYNCED" ] || die "e2e-$KEY was not published from refs/dat/run/$KEY"
[ "$(git -C "$SRC" log -1 --format='%an <%ae>' "refs/dat/run/$KEY")" = "dat relay e2e <relay-e2e@example.invalid>" ] \
  || die "the run's commit lacks the laptop's identity"
grep -l "\"e2e-$KEY\"" "$L"/data/local/prs/calcstack/*.json >/dev/null || die "no local PR record for e2e-$KEY"
[ -z "$(git --git-dir "$W/data/repos/remote/calcstack.git" remote)" ] || die "the worker's repository has a remote"
[ -z "$(git -C "$SRC" for-each-ref refs/dat-export)" ] || die "export refs were left in the laptop's checkout"
[ ! -e "$W/.env" ] || die "the worker root has an .env"
# Token values go to grep in a 0600 file, never on a command line.
TOKENS=$(umask 077 && mktemp /tmp/dat-relay-tokens.XXXXXX)
grep '^CLAUDE_TOKEN_' "$ROOT/.env" | cut -d= -f2- | tr -d '"'"'" | grep -v '^$' > "$TOKENS" || true
[ -s "$TOKENS" ] || die "no token values read from $ROOT/.env"
! grep -rqsF -f "$TOKENS" "$W" || die "a token reached the worker's disk"
rm -f "$TOKENS"; TOKENS=''
if [ -z "$DROP" ]; then
  # The job's end: both transcripts still start with the part from before the redo.
  for f in laptop worker; do
    [ "$f" = laptop ] && cur=$L/data/jobs/$JOB/stream.jsonl || cur=$W/data/jobs/$JOB/stream.jsonl
    cmp -s -n "$(stat -c %s "$L/fault1-$f.jsonl")" "$L/fault1-$f.jsonl" "$cur" || die "the $f transcript of $JOB changed before the redo's lines"
  done
fi
for job in $(started_jobs | sort -u); do
  out=$(same_transcript "$job" -d) || die "transcripts of $job differ: $out"
  echo "$job: $out"
done
box_gone() { [ -z "$(docker ps -aq --filter "label=dat.box=$KEY")" ]; }
wait_for "the worker to reap the box" 180 box_gone

if [ -n "$DROP" ]; then
  # The PR review track on the same worker (scripts/worker-review-loopback-e2e.sh, shortened to
  # its end state): one pass, posted, then the PR merges and the run is DONE.
  RSRC=$L/data/sandbox/calc
  mkdir -p "$RSRC/src"
  git -C "$RSRC" init -q -b master
  printf 'function add(a, b) {\n  return a + b;\n}\n\nmodule.exports = { add };\n' > "$RSRC/src/calc.js"
  git -C "$RSRC" add .
  git -C "$RSRC" -c user.name=Sandbox -c user.email=sandbox@example.invalid commit -q -m "chore: calc sandbox"
  git -C "$RSRC" switch -q -c CALC-90-div
  printf 'function div(a, b) {\n  return a / b;\n}\n\nmodule.exports = { div };\n' > "$RSRC/src/div.js"
  git -C "$RSRC" add src/div.js
  git -C "$RSRC" -c user.name=Colleague -c user.email=c@example.invalid commit -q -m "feat: add div"
  git -C "$RSRC" switch -q master
  cat > "$L/data/local/prs/calc/1.json" <<'EOF'
{"pr": {"id": 1, "url": "local://calc/pr/1"}, "title": "Add div", "body": "Adds div.", "branch": "CALC-90-div", "author": "colleague", "reviewers": ["me"], "state": "OPEN"}
EOF
  "$DAT" --root "$L" review calc 1 --on w --package opus-light
  rstate() { state_of "$RKEY"; }
  ris() { [ "$(rstate)" = "$1" ]; }
  rpoke() { sql "UPDATE issues SET ctx = json_set(ctx, '$.next_check', 0) WHERE key = ?" "$RKEY"; }
  wait_for "the review's MY_REVIEW" 1800 ris MY_REVIEW
  RWT=$(sql "SELECT json_extract(ctx, '$.worktree') FROM issues WHERE key = ?" "$RKEY")
  [[ $RWT == "$W"/data/worktrees/* ]] || die "the review checkout $RWT is not on the worker"
  CARD=$(sql "SELECT id FROM inbox WHERE team_id = ? AND kind = 'pr_review' AND state = 'open'" "$RKEY")
  [ -n "$CARD" ] || die "no open pr_review inbox item"
  "$DAT" --root "$L" answer "$CARD" post
  wait_for "the review's REVIEW_WATCH" 300 ris REVIEW_WATCH
  python3 - "$L/data/local/prs/calc/1.json" <<'PY'
import json, sys
p = sys.argv[1]; rec = json.load(open(p)); rec["state"] = "MERGED"; json.dump(rec, open(p, "w"))
PY
  rdone() { ris DONE || { ris REVIEW_WATCH && rpoke; return 1; }; }
  wait_for "the review's DONE" 300 rdone
  for job in $(sql "SELECT DISTINCT job_id FROM events WHERE team_id = ? AND kind = 'job_started'" "$RKEY"); do
    out=$(same_transcript "$job" -d) || die "transcripts of $job differ: $out"
    echo "$job: $out"
  done
  kill "$DROPPER" 2>/dev/null; wait "$DROPPER" 2>/dev/null; DROPPER=''
  [ "$(via)" = relay ] || die "dat worker status w --json: via $(via), not relay"
  echo "PASS: with dat-relay dropped every $DROP s, $KEY reached its PR and the review $RKEY reached DONE on paired worker w"
  exit 0
fi

# The box shell on the worker: the lead of a calcshell run (Planning, a box state) gets a
# socket from the worker daemon and calls it; the call's box_exec event comes to the laptop.
cat > "$L/data/local/issues/$KEY2.yaml" <<EOF
key: $KEY2
summary: Add sub to calcshell
description: |
  Repository: calcshell. First, before reading any file, run exactly this command with the
  Bash tool and check that it prints ok: \`dat-box -- echo ok\`. Then, in test.js, next to
  \`add\`, add \`sub\` with its own node:test case.
EOF
"$DAT" --root "$L" start "$KEY2" --package opus-light --on w
box_exec() { # <key>: the run's box_exec events of an "echo ok" call, as "<job> <exit>"
  sql "SELECT json_extract(json, '$.job_id'), json_extract(json, '$.exit') FROM events WHERE team_id = ? AND kind = 'box_exec' \
    AND json_extract(json, '$.command') LIKE '%echo ok%'" "$1"
}
called() { [ -n "$(box_exec "$KEY2")" ]; }
wait_for "a box_exec event of $KEY2 on the laptop" 1200 called
read -r SHELL_JOB SHELL_EXIT <<<"$(box_exec "$KEY2" | head -1)"
[ "$SHELL_EXIT" = 0 ] || die "dat-box -- echo ok exited $SHELL_EXIT in $SHELL_JOB"
[[ $SHELL_JOB == "$KEY2"-lead-* ]] || die "the box_exec event names job $SHELL_JOB, not a lead job of $KEY2"
[ -d "$W/data/jobs/$SHELL_JOB" ] || die "$SHELL_JOB did not run on the worker"
WT2=$(sql "SELECT json_extract(ctx, '$.worktree') FROM issues WHERE key = ?" "$KEY2")
[[ $WT2 == "$W"/data/worktrees/* ]] || die "the calcshell worktree $WT2 is not on the worker"
[ -n "$(sql "SELECT 1 FROM events WHERE team_id = ? AND kind = 'box_up'" "$KEY2")" ] || die "no box_up of $KEY2 on the laptop"
echo "box shell: $SHELL_JOB ran dat-box -- echo ok on the worker (exit 0); box_exec reached the laptop"
lead_done() { [ -n "$(sql "SELECT 1 FROM events WHERE job_id = ? AND kind = 'job_finished'" "$SHELL_JOB")" ]; }
wait_for "$SHELL_JOB to finish" 1200 lead_done
[ -n "$(sql "SELECT 1 FROM events WHERE team_id = ? AND kind = 'box_shell_closed' AND json_extract(json, '$.job_id') = ?" "$KEY2" "$SHELL_JOB")" ] \
  || die "no box_shell_closed of $SHELL_JOB on the laptop"
"$DAT" --root "$L" stop "$KEY2"
[ "$(via)" = relay ] || die "dat worker status w --json: via $(via), not relay"

if [ -n "$HOSTED" ]; then
  # Acceptance 7: revoke the worker's token; the relay drops the room within its 60 s snapshot interval.
  "$DAT" --root "$L" org token revoke "$WID"
  closed_4411() { "$DAT" --root "$W" worker connector relay show | grep -q 'closed 4411'; }
  wait_for "relay show to print closed 4411 after the revoke" 90 closed_4411
  echo "revoked $WID: $("$DAT" --root "$W" worker connector relay show | grep -m1 '^last relay event')"
  # A new machine token for the same handle; the room, its secret and the pairing stay.
  "$DAT" --root "$L" org token create --handle w --machine --out "$T/w2.token" > /dev/null
  "$DAT" --root "$W" worker connector relay token --token-file "$T/w2.token" > /dev/null
  [ "$("$DAT" --root "$W" worker connector relay show | awk '$1 == "room" {print $2}')" = "$ROOM" ] || die "relay token changed the room"
  ours "$CONNECTOR" "$W" && { kill "$CONNECTOR"; wait "$CONNECTOR" 2>/dev/null || true; }
  connector_up
  wait_for "the connector to register with the new token" 150 registered
  back_on_relay() { [ "$(via)" = relay ]; }
  wait_for "dat worker status w --json to say via relay again" 120 back_on_relay
  echo "acceptance 7: the revoked token closed with 4411; a new token with the same room and pairing is back via relay"
fi

echo "PASS: $KEY ran on paired worker w through dat-relay, survived a relay restart, a connector restart and a daemon restart, and was published from refs/dat/run/$KEY; $KEY2's lead used the worker's box shell"
