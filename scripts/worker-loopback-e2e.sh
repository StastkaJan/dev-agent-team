#!/usr/bin/env bash
# Loopback e2e for LAN workers (spec §10): a calcstack issue-track run on a second dat root on
# this machine, reached through `dat worker rpc` instead of SSH. Faults, both during the lead's
# job: the pipe is killed (a new pipe carries the job on, the transcript gets no duplicates),
# then the daemon is killed (the job is redone from its checkpoint). Runs Haiku agent jobs on
# your credentials.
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
DAT=$ROOT/target/debug/dat
KEY=CALCW-$(date +%s)
LOCK=$ROOT/data/boxes/$KEY.lock
# Set as they are made; the trap below copes with any of them still empty.
L='' W='' SRC='' SERVE='' LOCKER='' TOKENS='' VOLS_BEFORE='' VOLS_READ=''

sql() { python3 -c 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); [print(*r, sep="\t") for r in c.execute(sys.argv[2], sys.argv[3:])]' "$L/data/state.db" "$@"; }
die() { echo "FAIL: $*" >&2; exit 1; }
state() { [ -f "$L/data/state.db" ] && sql "SELECT state FROM issues WHERE key = ?" "$KEY"; true; }
# Every wait gives up at once when the run escalates, with its note.
not_escalated() {
  [ "$(state)" != ESCALATED ] || die "escalated: $(sql "SELECT json_extract(ctx, '$.note') FROM issues WHERE key = ?" "$KEY")"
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
root_ids() { local f; for f in "$L/data/root-id" "$W/data/root-id"; do [ -s "$f" ] && { cat "$f"; echo; }; done; true; }
leftovers() { # containers of this run's roots or key
  { for id in $(root_ids); do docker ps -aq --filter "label=dat.root-id=$id"; done
    docker ps -aq --filter "label=dat.box=$KEY"; docker ps -aq --filter "label=dat.egress=$KEY"; } | sort -u
}

cleanup() {
  local rc=$? p f
  set +e
  [ -n "$TOKENS" ] && rm -f "$TOKENS"
  [ -n "$SERVE" ] && { kill "$SERVE" 2>/dev/null; wait "$SERVE" 2>/dev/null; }
  if [ -n "$W" ]; then
    for f in "$L/data/workers/loop/rpc.pid" "$W/data/worker/daemon.pid"; do
      [ -e "$f" ] || continue
      if p=$(pid_on "$f" "$W"); then kill "$p" 2>/dev/null
      elif [ -n "$(cat "$f" 2>/dev/null)" ] && [ -d "/proc/$(cat "$f")" ]; then
        echo "cleanup: $f names a process not on $W; not killed" >&2; rc=1
      fi
    done
    sleep 1
    p=$(pid_on "$W/data/worker/daemon.pid" "$W") && kill -KILL "$p" 2>/dev/null
  fi
  if [ "${KEEP:-}" = 1 ]; then
    echo "kept: laptop root $L, worker root $W, run $KEY (lock $LOCK held by pid $LOCKER until this shell's pid $$ is gone)"
    return
  fi
  if [ "$rc" != 0 ] && [ -n "$W" ]; then # the logs outlive the roots, readable only by you
    mkdir -p "/tmp/dat-loopback-$KEY" && chmod 700 "/tmp/dat-loopback-$KEY"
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
  # Only cache volumes this run made (the list before it was read).
  [ -n "$VOLS_READ" ] && comm -13 <(echo "$VOLS_BEFORE" | sort) <(docker volume ls -q --filter name=dat-boxcache-calcstack- | sort) \
    | xargs -r docker volume rm >/dev/null 2>&1
  [ -n "$LOCKER" ] && kill "$LOCKER" 2>/dev/null
  rm -f "$LOCK"
  [ -n "$L" ] && rm -rf "$L"
  [ -n "$W" ] && rm -rf "$W"
  local left=""
  for id in $ids; do left+=$(docker ps -aq --filter "label=dat.root-id=$id"); done
  left+=$(docker ps -aq --filter "label=dat.box=$KEY")$(docker network ls -q --filter "label=dat.box=$KEY")
  if [ -n "$left" ]; then echo "cleanup: leftovers of $KEY remain: $left" >&2; rc=1
  else echo "cleanup: no containers, boxes or networks of $KEY or its roots remain"; fi
  exit "$rc"
}
trap cleanup EXIT

cargo build -q -p dat
L=$(mktemp -d /tmp/dat-laptop.XXXXXX)
W=$(mktemp -d /tmp/dat-worker.XXXXXX)
SRC=$L/data/sandbox/calcstack
VOLS_BEFORE=$(docker volume ls -q --filter name=dat-boxcache-calcstack-) && VOLS_READ=1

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
( flock -n 9 || exit 1; while kill -0 $$ 2>/dev/null; do sleep 5 9>&-; done ) 9>"$LOCK" &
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

RPC_PID=$L/data/workers/loop/rpc.pid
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

# Fault 1: the pipe dies mid-job; a new pipe carries the job on.
wait_for "the lead's job" 900 lead_started
JOB=$(lead_job)
wait_for "3 stream lines of $JOB on the worker" 300 lines_on_worker "$JOB" 3
running "$JOB" || die "$JOB finished before the pipe could be killed; rerun"
OLD_PIPE=$(live_pid "$RPC_PID" "$W")
AT_KILL=$(laptop_lines "$JOB")
kill "$OLD_PIPE"
echo "killed the pipe (pid $OLD_PIPE) during $JOB at $AT_KILL laptop lines"
new_pipe() { local p; p=$(pid_on "$RPC_PID" "$W") && [ "$p" != "$OLD_PIPE" ]; }
wait_for "a new pipe in $RPC_PID" 120 new_pipe
NEW_PIPE=$(live_pid "$RPC_PID" "$W")
grew() { [ "$(laptop_lines "$JOB")" -gt "$AT_KILL" ]; }
wait_for "the laptop's transcript of $JOB to grow past $AT_KILL lines over the new pipe" 300 grew
caught_up() { same_transcript "$JOB" -q; }
wait_for "the laptop's transcript of $JOB to catch up with the worker's" 120 caught_up
# The redo below appends to both files: keep this part to check it survives unchanged.
cp "$L/data/jobs/$JOB/stream.jsonl" "$L/fault1-laptop.jsonl"
cp "$W/data/jobs/$JOB/stream.jsonl" "$L/fault1-worker.jsonl"
out=$(same_lines "$L/fault1-laptop.jsonl" "$L/fault1-worker.jsonl") || die "the transcripts of $JOB differ after the reconnect: $out"
echo "new pipe pid $NEW_PIPE; after the reconnect: $out"

# Fault 2: the daemon dies mid-job; the job is redone from its checkpoint. A marker file in the
# worktree must be gone when it restarts (the redo resets and cleans to the checkpoint).
running "$JOB" || die "$JOB finished before the daemon could be killed; rerun"
WT=$(sql "SELECT json_extract(ctx, '$.worktree') FROM issues WHERE key = ?" "$KEY")
[[ $WT == "$W"/data/worktrees/* ]] || die "the run's worktree $WT is not on the worker"
CHECKPOINT=$(git -C "$WT" rev-parse HEAD)
: > "$WT/.dat-e2e-checkpoint-marker"
DAEMON=$(live_pid "$DAEMON_PID" "$W")
kill -9 "$DAEMON"
echo "killed the daemon (pid $DAEMON) during $JOB; worktree HEAD $CHECKPOINT"
wait_for "$JOB to finish with 'worker restarted'" 300 finished "$JOB" "worker restarted"
started_again() { [ "$(started_jobs | grep -c "^$JOB\$")" -ge 2 ]; }
wait_for "$JOB to be started again" 120 started_again
[ ! -e "$WT/.dat-e2e-checkpoint-marker" ] || die "the redo of $JOB did not reset the worktree"
[ "$(git -C "$WT" rev-parse HEAD)" = "$CHECKPOINT" ] || die "the redo of $JOB did not start from $CHECKPOINT"
echo "redo of $JOB started from $CHECKPOINT with the worktree reset (marker gone)"

# The run reaches the PR on the laptop.
reached_pr() { case "$(state)" in CI_WAIT|UAT|PR_READY|PR_MONITOR|DONE) return 0;; *) return 1;; esac; }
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
# Token values go to grep in a 0600 file, never on a command line.
TOKENS=$(mktemp /tmp/dat-loopback-tokens.XXXXXX)
grep '^CLAUDE_TOKEN_' "$ROOT/.env" | cut -d= -f2- | tr -d '"'"'" | grep -v '^$' > "$TOKENS" || true
[ -s "$TOKENS" ] || die "no token values read from $ROOT/.env"
! grep -rqsF -f "$TOKENS" "$W" || die "a token reached the worker's disk"
rm -f "$TOKENS"
# The job's end: both transcripts still start with the part from before the redo, and match.
for f in laptop worker; do
  [ "$f" = laptop ] && cur=$L/data/jobs/$JOB/stream.jsonl || cur=$W/data/jobs/$JOB/stream.jsonl
  cmp -s -n "$(stat -c %s "$L/fault1-$f.jsonl")" "$L/fault1-$f.jsonl" "$cur" || die "the $f transcript of $JOB changed before the redo's lines"
done
for job in $(started_jobs | sort -u); do
  out=$(same_transcript "$job" -d) || die "transcripts of $job differ: $out"
  echo "$job: $out"
done
box_gone() { [ -z "$(docker ps -aq --filter "label=dat.box=$KEY")" ]; }
wait_for "the worker to reap the box" 180 box_gone

echo "PASS: $KEY ran on the loopback worker ($W), survived a dropped pipe and a daemon restart, and was published from refs/dat/run/$KEY"
