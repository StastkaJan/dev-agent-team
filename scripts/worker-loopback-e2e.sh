#!/usr/bin/env bash
# Loopback e2e for LAN workers (spec §10): a calcstack issue-track run on a second dat root on
# this machine, reached through `dat worker rpc` instead of SSH. Faults, both during the lead's
# job: the pipe is killed (a new pipe carries the job on, the transcript gets no duplicates),
# then the daemon is killed (the job is redone from its checkpoint). Then a second run, of
# `calcshell` (the calcstack sandbox with `agent_shell: true`, in the laptop root's copy of the
# e2e profile), whose lead calls `dat-box -- echo ok`: its box_exec event must reach the
# laptop. A third run, of `calcstack2` with `--peer calcpeer` (peer repos, spec §10 "Worker"):
# the peer's worktree and bare clone must be on the worker and the baseline gate must run
# with the peer in its box (a `gate` event with `peers`). A fourth run, of `calcstack2` with
# `--peer calcpeer:rw` and a team package (writable peers, spec 2026-11-11 §7): the approved plan
# switches calcpeer to its own run branch in the worker's clone, the peer's commits are fetched
# back into the laptop's calcpeer clone (`refs/dat/run/<key>`) and published there with a linked
# MR beside calcstack2's. Needs `dat/agent-base` built from this checkout (`dat-box` sends its
# cwd). Runs Haiku agent jobs on your credentials.
#
# Both roots are temporary (a "laptop" root L and a "worker" root W under /tmp): this checkout's
# data/ and any `dat serve` on it are left alone, except for two shared things. The one
# `dat-proxy` reads allowlists from this checkout's data/proxy (both roots link to it, spec
# §11a), and a lock on data/boxes/<key>.lock here keeps an older serve of this checkout (whose
# box reaper predates `dat.root-id`) from reaping the run's box (each run's box).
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
KEY2=CALCSH-$(date +%s)
KEY3=CALCPR-$(date +%s)
KEY4=CALCRW-$(date +%s)
LOCK=$ROOT/data/boxes/$KEY.lock
LOCK2=$ROOT/data/boxes/$KEY2.lock
LOCK3=$ROOT/data/boxes/$KEY3.lock
LOCK4=$ROOT/data/boxes/$KEY4.lock
# Set as they are made; the trap below copes with any of them still empty.
L='' W='' SRC='' SERVE='' LOCKER='' TOKENS='' VOLS_BEFORE='' VOLS_READ=''

sql() { python3 -c 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); [print(*r, sep="\t") for r in c.execute(sys.argv[2], sys.argv[3:])]' "$L/data/state.db" "$@"; }
die() { echo "FAIL: $*" >&2; exit 1; }
# The run the waits are about (each later run sets it), so a timeout names that run's state.
RUN=$KEY
state() { [ -f "$L/data/state.db" ] && sql "SELECT state FROM issues WHERE key = ?" "$RUN"; true; }
# Every wait gives up at once when the run escalates, with its note.
not_escalated() {
  [ "$(state)" != ESCALATED ] || die "$RUN escalated: $(sql "SELECT json_extract(ctx, '$.note') FROM issues WHERE key = ?" "$RUN")"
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
leftovers() { # containers of this run's roots or keys
  local k
  { for id in $(root_ids); do docker ps -aq --filter "label=dat.root-id=$id"; done
    for k in "$KEY" "$KEY2" "$KEY3" "$KEY4"; do docker ps -aq --filter "label=dat.box=$k"; docker ps -aq --filter "label=dat.egress=$k"; done; } | sort -u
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
    echo "kept: laptop root $L, worker root $W, runs $KEY, $KEY2, $KEY3 and $KEY4 (locks held by pid $LOCKER until this shell's pid $$ is gone)"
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
  for n in $(docker network ls -q --filter "label=dat.box=$KEY") $(docker network ls -q --filter "label=dat.box=$KEY2") $(docker network ls -q --filter "label=dat.box=$KEY3") $(docker network ls -q --filter "label=dat.box=$KEY4"); do
    docker network disconnect -f "$n" dat-proxy >/dev/null 2>&1
    docker network rm "$n" >/dev/null 2>&1
  done
  # Only cache volumes this run made (the list before it was read).
  [ -n "$VOLS_READ" ] && comm -13 <(echo "$VOLS_BEFORE" | sort) <(docker volume ls -q --filter name=dat-boxcache-calcs | sort) \
    | xargs -r docker volume rm >/dev/null 2>&1
  [ -n "$LOCKER" ] && kill "$LOCKER" 2>/dev/null
  rm -f "$LOCK" "$LOCK2" "$LOCK3" "$LOCK4"
  [ -n "$L" ] && rm -rf "$L"
  [ -n "$W" ] && rm -rf "$W"
  local left=""
  for id in $ids; do left+=$(docker ps -aq --filter "label=dat.root-id=$id"); done
  for k in "$KEY" "$KEY2" "$KEY3" "$KEY4"; do left+=$(docker ps -aq --filter "label=dat.box=$k")$(docker network ls -q --filter "label=dat.box=$k"); done
  if [ -n "$left" ]; then echo "cleanup: leftovers of $KEY, $KEY2, $KEY3 or $KEY4 remain: $left" >&2; rc=1
  else echo "cleanup: no containers, boxes or networks of $KEY, $KEY2, $KEY3, $KEY4 or their roots remain"; fi
  exit "$rc"
}
trap cleanup EXIT

cargo build -q -p dat
L=$(mktemp -d "${TMPDIR:-/tmp}/dat-laptop.XXXXXX")
W=$(mktemp -d "${TMPDIR:-/tmp}/dat-worker.XXXXXX")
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
( flock -n 9 && flock -n 8 && flock -n 7 && flock -n 6 || exit 1; while kill -0 $$ 2>/dev/null; do sleep 5 9>&- 8>&- 7>&- 6>&-; done ) 9>"$LOCK" 8>"$LOCK2" 7>"$LOCK3" 6>"$LOCK4" &
LOCKER=$!
sleep 0.5
! flock -n "$LOCK" true || die "could not hold $LOCK"
! flock -n "$LOCK2" true || die "could not hold $LOCK2"
! flock -n "$LOCK3" true || die "could not hold $LOCK3"
! flock -n "$LOCK4" true || die "could not hold $LOCK4"

# The laptop root: this checkout's bundle (read-only links), its .env (linked, so no token
# copy), and a clone of the calcstack sandbox so the run's refs stay in the temp root.
# No images/: the laptop judges no worker images (worker::stale); this worker shares this
# machine's Docker, whose images carry no dat.setup label.
for d in prompts schemas packages; do ln -s "$ROOT/$d" "$L/$d"; done
# The profiles too, but e2e's repos.yaml is a copy with `calcshell`: the calcstack sandbox with
# `agent_shell: true`, for the second run.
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
  stack: { compose: docker-compose.yml, service: app, agent_shell: true, memory: 2g }
EOF
ln -s "$ROOT/.env" "$L/.env"
mkdir -p "$L/config/local/e2e" "$L/data/local/issues" "$L/data/sandbox"
cp "$ROOT/config/agents.yaml" "$L/config/agents.yaml"
echo e2e > "$L/config/active_profile"
git clone -q "$ROOT/data/sandbox/calcstack" "$SRC"
# The peered run's repos (calcstack2 and its peer calcpeer, as in the e2e profile).
for r in calcstack2 calcpeer; do
  [ -d "$ROOT/data/sandbox/$r/.git" ] || die "missing data/sandbox/$r: recreate it as in .claude/skills/dat-sandbox-e2e/SKILL.md (Peer repos, step 1)"
  git clone -q "$ROOT/data/sandbox/$r" "$L/data/sandbox/$r"
  git -C "$L/data/sandbox/$r" config user.name "dat loopback e2e"
  git -C "$L/data/sandbox/$r" config user.email loopback-e2e@example.invalid
done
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
RUN=$KEY2
"$DAT" --root "$L" start "$KEY2" --package opus-light --on loop
box_exec() { # <key>: the run's box_exec events of an "echo ok" call, as "<job> <exit>"
  sql "SELECT json_extract(json, '$.job_id'), json_extract(json, '$.exit') FROM events WHERE team_id = ? AND kind = 'box_exec' \
    AND json_extract(json, '$.command') LIKE '%echo ok%'" "$1"
}
state2() { sql "SELECT state FROM issues WHERE key = ?" "$KEY2"; }
called() {
  [ "$(state2)" != ESCALATED ] || die "$KEY2 escalated: $(sql "SELECT json_extract(ctx, '$.note') FROM issues WHERE key = ?" "$KEY2")"
  [ -n "$(box_exec "$KEY2")" ]
}
wait_for "a box_exec event of $KEY2 on the laptop" 1200 called
read -r SHELL_JOB SHELL_EXIT <<<"$(box_exec "$KEY2" | head -1)"
[ "$SHELL_EXIT" = 0 ] || die "dat-box -- echo ok exited $SHELL_EXIT in $SHELL_JOB"
[[ $SHELL_JOB == "$KEY2"-lead-* ]] || die "the box_exec event names job $SHELL_JOB, not a lead job of $KEY2"
[ -d "$W/data/jobs/$SHELL_JOB" ] || die "$SHELL_JOB did not run on the worker"
WT2=$(sql "SELECT json_extract(ctx, '$.worktree') FROM issues WHERE key = ?" "$KEY2")
[[ $WT2 == "$W"/data/worktrees/* ]] || die "the calcshell worktree $WT2 is not on the worker"
[ -n "$(sql "SELECT 1 FROM events WHERE team_id = ? AND kind = 'box_up'" "$KEY2")" ] || die "no box_up of $KEY2 on the laptop"
echo "box shell: $SHELL_JOB ran dat-box -- echo ok on the worker (exit 0); box_exec reached the laptop"
# The job's end closes its shell on the worker; that event comes back too. Then the run stops
# (the trap removes its box).
lead_done() { [ -n "$(sql "SELECT 1 FROM events WHERE job_id = ? AND kind = 'job_finished'" "$SHELL_JOB")" ]; }
wait_for "$SHELL_JOB to finish" 1200 lead_done
[ -n "$(sql "SELECT 1 FROM events WHERE team_id = ? AND kind = 'box_shell_closed' AND json_extract(json, '$.job_id') = ?" "$KEY2" "$SHELL_JOB")" ] \
  || die "no box_shell_closed of $SHELL_JOB on the laptop"
"$DAT" --root "$L" stop "$KEY2"

# Peer repos on the worker: calcstack2 (primary) with read-only peer calcpeer. The peer's commit
# is fetched into the worker's bare clone and checked out at data/worktrees/peers/<repo>/<key>,
# and the baseline gate runs in a box with the peer (a `gate` event naming its sha).
cat > "$L/data/local/issues/$KEY3.yaml" <<EOF
key: $KEY3
summary: Add sub to calcstack2
description: |
  Repository: calcstack2. In test.js, next to \`add\`, add \`sub\` with its own node:test case.
EOF
RUN=$KEY3
"$DAT" --root "$L" start "$KEY3" --package opus-light --on loop --peer calcpeer
state3() { sql "SELECT state FROM issues WHERE key = ?" "$KEY3"; }
peered_gate() { # <key>: the run's green gate events that name the peer, as "<name> <peer sha>"
  sql "SELECT json_extract(json, '$.name'), json_extract(json, '$.peers.calcpeer') FROM events WHERE team_id = ? AND kind = 'gate' \
    AND json_extract(json, '$.ok') = 1 AND json_extract(json, '$.peers.calcpeer') IS NOT NULL" "$1"
}
gated() {
  [ "$(state3)" != ESCALATED ] || die "$KEY3 escalated: $(sql "SELECT json_extract(ctx, '$.note') FROM issues WHERE key = ?" "$KEY3")"
  [ -n "$(peered_gate "$KEY3")" ]
}
wait_for "a green gate event of $KEY3 with the peer's sha" 1200 gated
read -r GATE_NAME PEER_SHA <<<"$(peered_gate "$KEY3" | head -1)"
[[ $PEER_SHA =~ ^[0-9a-f]{40}$ ]] || die "the gate event of $KEY3 names peer sha '$PEER_SHA'"
[ "$PEER_SHA" = "$(git -C "$L/data/sandbox/calcpeer" rev-parse master)" ] || die "the peer ran at $PEER_SHA, not calcpeer's master"
PEER_WT=$W/data/worktrees/peers/calcpeer/$KEY3
[ "$(git -C "$PEER_WT" rev-parse HEAD)" = "$PEER_SHA" ] || die "the peer's worktree $PEER_WT is not at $PEER_SHA"
[ "$(git --git-dir "$W/data/repos/remote/calcpeer.git" rev-parse "$PEER_SHA^{commit}")" = "$PEER_SHA" ] || die "the worker's calcpeer.git lacks $PEER_SHA"
WT3=$(sql "SELECT json_extract(ctx, '$.worktree') FROM issues WHERE key = ?" "$KEY3")
[[ $WT3 == "$W"/data/worktrees/* ]] || die "the $KEY3 worktree $WT3 is not on the worker"
[ -n "$(sql "SELECT 1 FROM events WHERE team_id = ? AND kind = 'peer_checked_out' AND json_extract(json, '$.repo') = 'calcpeer'" "$KEY3")" ] || die "no peer_checked_out of $KEY3"
echo "peers: $KEY3's $GATE_NAME gate ran with calcpeer at $PEER_SHA, checked out on the worker at $PEER_WT"
"$DAT" --root "$L" stop "$KEY3"

# A writable peer on the worker: calcstack2 with calcpeer pre-marked `:rw`, on the default team
# package (the light one can't make a peer writable). The plan card is approved here; the switch
# makes the peer's run branch in the worker's clone, chunks commit there, each checkpoint comes
# back into the laptop's calcpeer clone, and publish pushes it with a linked MR in each repo.
cat > "$L/data/local/issues/$KEY4.yaml" <<EOF
key: $KEY4
summary: Add a shout helper to calcpeer and a greet helper to calcstack2
description: |
  Repository: calcstack2, with calcpeer as a peer. Two repositories change. In calcpeer, add an exported function \`shout(s)\` to echo.js that
  returns \`s.toUpperCase() + "!"\`, with its own node:test case. In calcstack2, add calc.js
  exporting \`greet(name)\` that returns \`"hello " + name\`, with its own node:test case.
  Keep every existing test.
EOF
RUN=$KEY4
"$DAT" --root "$L" start "$KEY4" --on loop --peer calcpeer:rw
state4() { sql "SELECT state FROM issues WHERE key = ?" "$KEY4"; }
ok4() {
  [ "$(state4)" != ESCALATED ] || die "$KEY4 escalated: $(sql "SELECT json_extract(ctx, '$.note') FROM issues WHERE key = ?" "$KEY4")"
}
plan_card() { sql "SELECT id FROM inbox WHERE team_id = ? AND kind = 'plan_review' AND state = 'open'" "$KEY4" | head -1; }
carded() { ok4; [ -n "$(plan_card)" ]; }
wait_for "$KEY4's plan card" 1800 carded
CARD=$(plan_card)
LINE=$(sql "SELECT json_extract(body_json, '$.repos') FROM inbox WHERE id = ?" "$CARD")
[[ $LINE == "MRs in: calcstack2, calcpeer"* ]] || die "$KEY4's plan card says '$LINE', not MRs in both repos"
"$DAT" --root "$L" answer "$CARD" approve
switched() { ok4; [ -n "$(sql "SELECT 1 FROM events WHERE team_id = ? AND kind = 'peer_writable' AND json_extract(json, '$.repo') = 'calcpeer'" "$KEY4")" ]; }
wait_for "calcpeer to become writable in $KEY4" 600 switched
PEER_WT4=$W/data/worktrees/peers/calcpeer/$KEY4
[ "$(git -C "$PEER_WT4" symbolic-ref --short HEAD)" = "e2e-$KEY4" ] || die "the worker's calcpeer worktree is not on e2e-$KEY4"
echo "writable peer: calcpeer switched to e2e-$KEY4 in the worker's clone"
peer_state() { # <field>: calcpeer's `state.<field>` in the run's ctx
  sql "SELECT json_extract(p.value, '$.state.' || ?2) FROM issues, json_each(issues.ctx, '$.peers') p
    WHERE issues.key = ?1 AND json_extract(p.value, '$.repo') = 'calcpeer'" "$KEY4" "$1"
}
CALCPEER=$L/data/sandbox/calcpeer
fetched_back() {
  ok4
  local s; s=$(peer_state synced_sha)
  [ -n "$s" ] && [ "$s" != "$(peer_state base_sha)" ] && [ "$(git -C "$CALCPEER" rev-parse -q --verify "refs/dat/run/$KEY4")" = "$s" ]
}
wait_for "a calcpeer commit of $KEY4 fetched back into the laptop's clone" 2400 fetched_back
echo "fetch back: calcpeer refs/dat/run/$KEY4 at $(peer_state synced_sha)"
reached_pr4() { ok4; case "$(state4)" in CI_WAIT|UAT|PR_READY|PR_MONITOR|DONE) return 0;; *) return 1;; esac; }
wait_for "$KEY4's MRs" 3600 reached_pr4
PUSHED=$(peer_state pushed_sha)
[ -n "$PUSHED" ] && [ "$(git -C "$CALCPEER" rev-parse "refs/heads/e2e-$KEY4")" = "$PUSHED" ] || die "calcpeer's e2e-$KEY4 is not its pushed_sha '$PUSHED'"
[ "$(git -C "$CALCPEER" log -1 --format='%an <%ae>' "e2e-$KEY4")" = "dat loopback e2e <loopback-e2e@example.invalid>" ] \
  || die "calcpeer's run commit lacks the laptop's identity"
for r in calcstack2 calcpeer; do
  f=$(grep -l "\"e2e-$KEY4\"" "$L"/data/local/prs/$r/*.json 2>/dev/null | head -1)
  [ -n "$f" ] || die "no local MR record of $r for e2e-$KEY4"
  python3 -c 'import json,sys; b=json.load(open(sys.argv[1]))["body"]; sys.exit(0 if "### Related MRs" in b else 1)' "$f" \
    || die "$r's MR body lacks Related MRs"
done
[ -z "$(git --git-dir "$W/data/repos/remote/calcpeer.git" remote)" ] || die "the worker's calcpeer.git has a remote"
echo "writable peer: $KEY4 published calcpeer from refs/dat/run/$KEY4 with linked MRs in both repos"
"$DAT" --root "$L" stop "$KEY4"

echo "PASS: $KEY ran on the loopback worker ($W), survived a dropped pipe and a daemon restart, and was published from refs/dat/run/$KEY; $KEY2's lead used the worker's box shell; $KEY3's gate ran with a peer checked out on the worker; $KEY4's writable peer was switched, fetched back and published"
