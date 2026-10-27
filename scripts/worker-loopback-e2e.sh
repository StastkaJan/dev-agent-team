#!/usr/bin/env bash
# Loopback e2e for LAN workers (spec §10): a calcstack issue-track run on a second dat root on
# this machine, reached through `dat worker rpc` instead of SSH. Faults, both during the lead's
# job: the pipe is killed (the job resumes, the transcript gets no duplicates), then the daemon
# is killed (the job is redone from its checkpoint). Runs Haiku agent jobs on your credentials.
#
# Both roots are temporary (a "laptop" root L and a "worker" root W under /tmp): this checkout's
# data/ and any `dat serve` on it are left alone, except for two shared things. The one
# `dat-proxy` reads allowlists from this checkout's data/proxy (both roots link to it, spec
# §11a), and a lock on data/boxes/<key>.lock here keeps an older serve of this checkout (whose
# box reaper predates `dat.root-id`) from reaping the run's box.
set -euo pipefail
if [ "${DAT_WORKER_E2E:-}" != 1 ]; then
  echo "skipped: set DAT_WORKER_E2E=1 (runs Haiku agent jobs on your Claude credentials)"
  exit 0
fi
cd "$(dirname "$0")/.."
ROOT=$PWD
unset DAT_ROOT
export CARGO_HOME=${CARGO_HOME:-/tmp/dat-cargo-home} DAT_PROFILE=e2e
cargo build -q -p dat
DAT=$ROOT/target/debug/dat
L=$(mktemp -d /tmp/dat-laptop.XXXXXX)
W=$(mktemp -d /tmp/dat-worker.XXXXXX)
KEY=CALCW-$(date +%s)
SRC=$L/data/sandbox/calcstack
LOCK=$ROOT/data/boxes/$KEY.lock
SERVE='' LOCKER=''
VOLS_BEFORE=$(docker volume ls -q --filter name=dat-boxcache-calcstack-)

sql() { python3 -c 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); [print(*r, sep="\t") for r in c.execute(sys.argv[2], sys.argv[3:])]' "$L/data/state.db" "$@"; }
die() { echo "FAIL: $*" >&2; exit 1; }
wait_for() { # <what> <seconds> <command…>
  local what=$1 secs=$2; shift 2
  for ((i = 0; i < secs; i++)); do "$@" && return 0; sleep 1; done
  die "timed out after ${secs}s waiting for $what"
}
# Only pids from this run's own roots, never by name.
kill_pidfile() { local p; p=$(cat "$1" 2>/dev/null) && [ -n "$p" ] && kill "${2:--TERM}" "$p" 2>/dev/null || true; }
root_ids() { local f; for f in "$L/data/root-id" "$W/data/root-id"; do [ -s "$f" ] && { cat "$f"; echo; }; done; true; }
leftovers() { # containers of this run's roots or key
  { for id in $(root_ids); do docker ps -aq --filter "label=dat.root-id=$id"; done
    docker ps -aq --filter "label=dat.box=$KEY"; docker ps -aq --filter "label=dat.egress=$KEY"; } | sort -u
}

cleanup() {
  local rc=$?
  set +e
  [ -n "$SERVE" ] && { kill "$SERVE" 2>/dev/null; wait "$SERVE" 2>/dev/null; }
  kill_pidfile "$L/data/workers/loop/rpc.pid"
  kill_pidfile "$W/data/worker/daemon.pid"
  sleep 1
  kill_pidfile "$W/data/worker/daemon.pid" -KILL
  if [ "${KEEP:-}" = 1 ]; then
    echo "kept: laptop root $L, worker root $W, run $KEY (lock $LOCK held by pid $LOCKER)"
    return
  fi
  if [ "$rc" != 0 ]; then # the logs outlive the roots (no secrets in them)
    mkdir -p "/tmp/dat-loopback-$KEY"
    cp "$L/data/e2e-worker.log" "$W/data/worker/daemon.log" "/tmp/dat-loopback-$KEY/" 2>/dev/null
    echo "logs: /tmp/dat-loopback-$KEY"
  fi
  local ids c k n; ids=$(root_ids)
  for c in $(leftovers); do # a box's allowlist is named by its label; it lives in this checkout
    k=$(docker inspect -f '{{index .Config.Labels "dat.proxykey"}}' "$c" 2>/dev/null)
    [[ $k =~ ^box-[0-9a-f]+$ ]] && rm -f "$ROOT/data/proxy/allow/$k"
  done
  leftovers | xargs -r docker rm -f >/dev/null 2>&1
  for n in $(docker network ls -q --filter "label=dat.box=$KEY"); do
    docker network disconnect -f "$n" dat-proxy >/dev/null 2>&1
    docker network rm "$n" >/dev/null 2>&1
  done
  comm -13 <(echo "$VOLS_BEFORE" | sort) <(docker volume ls -q --filter name=dat-boxcache-calcstack- | sort) \
    | xargs -r docker volume rm >/dev/null 2>&1
  [ -n "$LOCKER" ] && kill "$LOCKER" 2>/dev/null
  rm -f "$LOCK"
  rm -rf "$L" "$W"
  local left=""
  for id in $ids; do left+=$(docker ps -aq --filter "label=dat.root-id=$id"); done
  left+=$(docker ps -aq --filter "label=dat.box=$KEY")$(docker network ls -q --filter "label=dat.box=$KEY")
  if [ -n "$left" ]; then echo "cleanup: leftovers of $KEY remain: $left" >&2; rc=1
  else echo "cleanup: no containers, boxes or networks of $KEY or its roots remain"; fi
  exit "$rc"
}
trap cleanup EXIT

# Preconditions (see the dat-sandbox-e2e skill for recreating the calcstack sandbox).
[ -d "$ROOT/data/sandbox/calcstack/.git" ] || die "missing data/sandbox/calcstack: recreate it as in .claude/skills/dat-sandbox-e2e/SKILL.md (Stack box, step 1)"
docker info --format '{{json .Runtimes}}' | grep -q sysbox-runc || die "Sysbox is needed for the calcstack box"
for d in "$L" "$W"; do
  opts=$(findmnt -no OPTIONS --target "$d")
  [[ $opts == *nosuid* && $opts == *nodev* ]] || die "$d must be on a nosuid,nodev mount (TMPDIR)"
done
grep -q '^CLAUDE_TOKEN_' "$ROOT/.env" 2>/dev/null || die "no CLAUDE_TOKEN_* in $ROOT/.env"

# Guard against an older serve of this checkout reaping the box (see the header).
mkdir -p "$ROOT/data/boxes"
( flock -n 9 || exit 1; exec sleep infinity ) 9>"$LOCK" &
LOCKER=$!
sleep 0.5
! flock -n "$LOCK" true || die "could not hold $LOCK"

# The laptop root: this checkout's bundle (read-only links), its .env (linked, so no token
# copy), and a clone of the calcstack sandbox so the run's refs stay in the temp root.
for d in profiles prompts schemas packages images; do ln -s "$ROOT/$d" "$L/$d"; done
ln -s "$ROOT/.env" "$L/.env"
mkdir -p "$L/config/local/e2e" "$L/data/local/issues" "$L/data/sandbox"
cp "$ROOT/config/agents.yaml" "$L/config/agents.yaml"
echo e2e > "$L/config/active_profile"
git clone -q "$ROOT/data/sandbox/calcstack" "$SRC"
# The run's commits carry the laptop checkout's identity, on the worker too (spec §11a).
git -C "$SRC" config user.name "dat loopback e2e"
git -C "$SRC" config user.email loopback-e2e@example.invalid
# One Docker serves all roots, so the one dat-proxy (mounting this checkout's data/proxy/allow)
# must see every root's allowlists (spec §11a).
ln -s "$ROOT/data/proxy" "$L/data/proxy"
# The worker root.
mkdir -p "$W/data"
ln -s "$ROOT/data/proxy" "$W/data/proxy"

# The loopback worker, in the laptop's local layer only.
printf 'workers:\n  loop:\n    root: %s\n    command: [%s, --root, %s, worker, rpc]\n' "$W" "$DAT" "$W" > "$L/config/local/e2e/profile.yaml"

# Many small steps keep the lead's job running long enough for both faults.
cat > "$L/data/local/issues/$KEY.yaml" <<EOF
key: $KEY
summary: Add sub, mul and div to calcstack
description: |
  Repository: calcstack. In test.js, next to \`add\`, add \`sub\`, \`mul\` and \`div\` (div throws
  on a zero divisor), each with its own node:test case. Keep the existing tests. Work in small
  steps: read test.js, add one function and its test, run \`node --check test.js\`, then the next.
EOF

echo "laptop root $L, worker root $W, run $KEY"
"$DAT" --root "$L" start "$KEY" --package opus-light --on loop
"$DAT" --root "$L" serve --model haiku > "$L/data/e2e-worker.log" 2>&1 &
SERVE=$!

started_jobs() { sql "SELECT job_id FROM events WHERE team_id = ? AND kind = 'job_started' ORDER BY seq" "$KEY"; }
lead_job() { sql "SELECT job_id FROM events WHERE team_id = ? AND kind = 'job_started' AND json_extract(json, '$.role') = 'lead' ORDER BY seq" "$KEY" | head -1; }
lead_started() { [ -n "$(lead_job)" ]; }
lines() { { wc -l < "$W/data/jobs/$1/stream.jsonl"; } 2>/dev/null || echo 0; }
lines_on_worker() { [ "$(lines "$1")" -ge "$2" ]; }
running() { [ -z "$(sql "SELECT 1 FROM events WHERE job_id = ? AND kind = 'job_finished'" "$1")" ]; }
finished() { [ -n "$(sql "SELECT 1 FROM events WHERE job_id = ? AND kind = 'job_finished' AND json_extract(json, '$.error') IS ?2" "$1" "$2")" ]; }
# The two transcripts match, or differ by one line: the documented edge of a kill between a
# line's write and its delivery (spec §4.3 applies events once per seq; the line itself is the gap).
same_transcript() {
  python3 - "$L/data/jobs/$1/stream.jsonl" "$W/data/jobs/$1/stream.jsonl" <<'PY'
import sys
a, b = (open(p).read().splitlines() for p in sys.argv[1:3])
if a == b:
    sys.exit(0)
long, short = (a, b) if len(a) > len(b) else (b, a)
ok = len(long) == len(short) + 1 and any(long[:i] + long[i + 1:] == short for i in range(len(long)))
print(f"laptop {len(a)} lines, worker {len(b)} lines", file=sys.stderr)
sys.exit(0 if ok else 1)
PY
}

# Fault 1: the pipe dies mid-job; the job resumes on a new pipe.
wait_for "the lead's job" 900 lead_started
JOB=$(lead_job)
wait_for "3 stream lines of $JOB on the worker" 300 lines_on_worker "$JOB" 3
running "$JOB" || die "$JOB finished before the pipe could be killed; rerun"
kill "$(cat "$L/data/workers/loop/rpc.pid")"
echo "killed the pipe during $JOB"
SEEN=$(lines "$JOB")
wait_for "$JOB to go on after the reconnect" 300 lines_on_worker "$JOB" $((SEEN + 2))
# The laptop's transcript, delivered over two pipes, has no line twice and follows the
# worker's (it may lag behind; one missing line is the documented kill edge).
python3 - "$L/data/jobs/$JOB/stream.jsonl" "$W/data/jobs/$JOB/stream.jsonl" <<'PY' || die "the laptop's transcript of $JOB is not the worker's after the reconnect"
import sys
a, b = (open(p).read().splitlines() for p in sys.argv[1:3])
dups = len(a) - len(set(a))
gap = next((i for i, (x, y) in enumerate(zip(a, b)) if x != y), min(len(a), len(b)))
ok = dups == 0 and len(a) <= len(b) and (a == b[:len(a)] or a[gap:] == b[gap + 1:len(a) + 1])
print(f"after the reconnect: laptop {len(a)} lines, worker {len(b)}, duplicates {dups}")
sys.exit(0 if ok else 1)
PY

# Fault 2: the daemon dies mid-job; the job is redone from its checkpoint.
running "$JOB" || die "$JOB finished before the daemon could be killed; rerun"
kill -9 "$(cat "$W/data/worker/daemon.pid")"
echo "killed the daemon during $JOB"
wait_for "$JOB to be redone after the restart" 300 finished "$JOB" "worker restarted"
started_again() { [ "$(started_jobs | grep -c "^$JOB\$")" -ge 2 ]; }
wait_for "$JOB to be started again" 120 started_again

# The run reaches the PR on the laptop.
state() { sql "SELECT state FROM issues WHERE key = ?" "$KEY"; }
reached_pr() { case "$(state)" in CI_WAIT|UAT|PR_READY|PR_MONITOR|DONE) return 0;; ESCALATED) die "escalated: $(sql "SELECT json_extract(ctx, '$.note') FROM issues WHERE key = ?" "$KEY")";; *) return 1;; esac; }
wait_for "the PR" 1800 reached_pr
echo "state: $(state)"

[ -n "$(sql "SELECT 1 FROM events WHERE team_id = ? AND kind = 'box_up'" "$KEY")" ] || die "no box_up: the gates did not run in a box"
SYNCED=$(sql "SELECT json_extract(ctx, '$.synced_sha') FROM issues WHERE key = ?" "$KEY")
[ "$(git -C "$SRC" rev-parse "refs/dat/run/$KEY")" = "$SYNCED" ] || die "refs/dat/run/$KEY is not ctx.synced_sha"
[ "$(git -C "$SRC" rev-parse "refs/heads/e2e-$KEY")" = "$SYNCED" ] || die "e2e-$KEY was not published from refs/dat/run/$KEY"
[ "$(git -C "$SRC" log -1 --format='%an <%ae>' "refs/dat/run/$KEY")" = "dat loopback e2e <loopback-e2e@example.invalid>" ] \
  || die "the run's commit lacks the laptop's identity"
grep -l "\"e2e-$KEY\"" "$L"/data/local/prs/calcstack/*.json >/dev/null || die "no local PR record for e2e-$KEY"
[ -z "$(git --git-dir "$W/data/repos/remote/calcstack.git" remote)" ] || die "the worker's repository has a remote"
[ -z "$(git -C "$SRC" for-each-ref refs/dat-export)" ] || die "export refs were left in the laptop's checkout"
[ ! -e "$W/.env" ] || die "the worker root has an .env"
while IFS= read -r token; do
  [ -z "$token" ] || ! grep -rqsF -- "$token" "$W" || die "a token reached the worker's disk"
done < <(grep '^CLAUDE_TOKEN_' "$ROOT/.env" | cut -d= -f2- | tr -d '"'"'")
for job in $(started_jobs | sort -u); do
  same_transcript "$job" || die "transcripts of $job differ by more than one line"
done
box_gone() { [ -z "$(docker ps -aq --filter "label=dat.box=$KEY")" ]; }
wait_for "the worker to reap the box" 180 box_gone

echo "PASS: $KEY ran on the loopback worker ($W), survived a dropped pipe and a daemon restart, and was published from refs/dat/run/$KEY"
