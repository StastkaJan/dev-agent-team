#!/usr/bin/env bash
# Loopback e2e for PR reviews on a LAN worker (run host selection, Plan 2): a colleague's PR on
# the `calc` sandbox, reviewed by opus-light on Haiku on a second dat root on this machine,
# reached through `dat worker rpc` instead of SSH. The first pass runs on the worker; the review
# is posted from the laptop; with the worker daemon killed, the watch still polls from the laptop;
# a new commit gives an incremental second pass (the pipe restarts the daemon); the PR merges and
# the finished review's checkout and refs are cleaned up. Runs Haiku agent jobs on your
# credentials. Reviews need no box, so no Sysbox and no stack.
#
# Both roots are temporary (a "laptop" root L and a "worker" root W under /tmp). Only two things
# are shared with the app root (DAT_E2E_APP_ROOT, default this checkout): the CLAUDE_TOKEN_*
# lines of its .env are copied into L (0600; nothing is written to the app root's .env), and
# both roots link its data/proxy, because the one `dat-proxy` on this Docker reads allowlists
# from there (agent jobs add and remove their own file in data/proxy/allow; the box allowlist
# reaper of `dat serve` removes only files named with its own root's id).
set -euo pipefail
if [ "${DAT_WORKER_REVIEW_E2E:-}" != 1 ]; then
  echo "skipped: set DAT_WORKER_REVIEW_E2E=1 (runs Haiku agent jobs on your Claude credentials)"
  exit 0
fi
cd "$(dirname "$0")/.."
ROOT=$PWD
APP=${DAT_E2E_APP_ROOT:-$ROOT}
unset DAT_ROOT
export CARGO_HOME=${CARGO_HOME:-/tmp/dat-cargo-home} DAT_PROFILE=e2e
DAT=$ROOT/target/debug/dat
KEY=calc-pr1
# Set as they are made; the trap below copes with any of them still empty.
L='' W='' SRC='' SERVE='' TOKENS=''

sql() { python3 -c 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); [print(*r, sep="\t") for r in c.execute(sys.argv[2], sys.argv[3:])]; c.commit()' "$L/data/state.db" "$@"; }
die() { echo "FAIL: $*" >&2; exit 1; }
state() { [ -f "$L/data/state.db" ] && sql "SELECT state FROM issues WHERE key = ?" "$KEY"; true; }
ctx() { sql "SELECT json_extract(ctx, ?) FROM issues WHERE key = ?" "$1" "$KEY"; }
# Every wait gives up at once when the run escalates, with its note.
not_escalated() {
  [ "$(state)" != ESCALATED ] || die "escalated: $(ctx '$.note')"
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
leftovers() { for id in $(root_ids); do docker ps -aq --filter "label=dat.root-id=$id"; done | sort -u; }

# The copied token values, one per line, for `grep -f` (never on a command line).
token_values() { cut -d= -f2- "$L/.env" | tr -d '"'"'" | grep -v '^$'; }
# A failed run's logs outlive the roots: in a new dir of this run, readable only by you, and a
# log holding a copied token value is dropped rather than kept.
keep_logs() {
  local logs t f
  logs=$(umask 077 && mktemp -d /tmp/dat-review-loopback.XXXXXX) || return
  (
    umask 077
    cp "$L/data/e2e-review.log" "$W/data/worker/daemon.log" "$logs/" 2>/dev/null
    [ -f "$L/data/state.db" ] && sql "SELECT seq, kind, job_id, json FROM events WHERE team_id = ? ORDER BY seq" "$KEY" > "$logs/events.tsv" 2>/dev/null
  )
  t=$(umask 077 && mktemp /tmp/dat-review-loopback-tokens.XXXXXX) || { rm -rf "$logs"; return; }
  token_values > "$t" 2>/dev/null
  if [ -s "$t" ]; then
    for f in "$logs"/*; do
      [ -f "$f" ] && grep -qF -f "$t" "$f" && { rm -f "$f"; echo "cleanup: dropped $(basename "$f"): it holds a Claude token" >&2; }
    done
  fi
  rm -f "$t"
  echo "logs: $logs"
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
    echo "kept: laptop root $L, worker root $W, run $KEY"
    return
  fi
  if [ "$rc" != 0 ] && [ -n "$W" ]; then keep_logs; fi
  local ids; ids=$(root_ids)
  leftovers | xargs -r docker rm -f >/dev/null 2>&1
  [ -n "$L" ] && rm -rf "$L"
  [ -n "$W" ] && rm -rf "$W"
  local left=""
  for id in $ids; do left+=$(docker ps -aq --filter "label=dat.root-id=$id"); done
  if [ -n "$left" ]; then echo "cleanup: containers of this run's roots remain: $left" >&2; rc=1
  else echo "cleanup: no containers of this run's roots remain"; fi
  exit "$rc"
}
trap cleanup EXIT

cargo build -q -p dat
L=$(mktemp -d /tmp/dat-review-laptop.XXXXXX)
W=$(mktemp -d /tmp/dat-review-worker.XXXXXX)
SRC=$L/data/sandbox/calc

grep -q '^CLAUDE_TOKEN_' "$APP/.env" 2>/dev/null || die "no CLAUDE_TOKEN_* in $APP/.env (set DAT_E2E_APP_ROOT to the app's root)"
[ -d "$APP/data/proxy" ] || die "no $APP/data/proxy: the root whose dat-proxy runs on this Docker (DAT_E2E_APP_ROOT)"

# The laptop root: this checkout's bundle (read-only links), the app root's Claude tokens (a
# 0600 copy of those lines only), and the calc sandbox as repository `calc`.
# No images/: the laptop judges no worker images (worker::stale); this worker shares this
# machine's Docker, whose images carry no dat.setup label.
for d in prompts schemas packages profiles; do ln -s "$ROOT/$d" "$L/$d"; done
(umask 077 && grep '^CLAUDE_TOKEN_' "$APP/.env" > "$L/.env")
mkdir -p "$L/config/local/e2e" "$L/data/local/prs/calc" "$L/data/sandbox"
cp "$ROOT/config/agents.yaml" "$L/config/agents.yaml"
echo e2e > "$L/config/active_profile"
if [ -d "$APP/data/sandbox/calc/.git" ]; then
  git clone -q "$APP/data/sandbox/calc" "$SRC"
  # fetch_pr fetches from `origin` when there is one: the PR branch lives only in this clone.
  git -C "$SRC" remote remove origin
else # data/ is gitignored: a minimal calc sandbox (master, one commit) when there is none
  mkdir -p "$SRC/src" "$SRC/tests"
  git -C "$SRC" init -q -b master
  cat > "$SRC/src/calc.js" <<'EOF'
function add(a, b) {
  return a + b;
}

module.exports = { add };
EOF
  cat > "$SRC/tests/calc.test.js" <<'EOF'
const test = require('node:test');
const assert = require('node:assert');
const { add } = require('../src/calc');

test('add', () => assert.strictEqual(add(2, 3), 5));
EOF
  git -C "$SRC" add .
  git -C "$SRC" -c user.name=Sandbox -c user.email=sandbox@example.invalid commit -q -m "chore: calc sandbox"
fi
[ -z "$(git -C "$SRC" remote)" ] || die "$SRC has a remote"
ln -s "$APP/data/proxy" "$L/data/proxy"
cat > "$L/config/local/e2e/repos.yaml" <<'EOF'
calc:
  vcs: local
  source: data/sandbox/calc
  base: master
EOF
# The worker root.
mkdir -p "$W/data"
ln -s "$APP/data/proxy" "$W/data/proxy"
# The loopback worker, in the laptop's local layer only.
printf 'workers:\n  loop:\n    root: %s\n    command: [%s, --root, %s, worker, rpc]\n' "$W" "$DAT" "$W" > "$L/config/local/e2e/profile.yaml"

# The colleague's PR: div without a zero check, on its own branch of the clone.
git -C "$SRC" switch -q -c CALC-90-div master
cat > "$SRC/src/div.js" <<'EOF'
function div(a, b) {
  return a / b;
}

module.exports = { div };
EOF
git -C "$SRC" add src/div.js
git -C "$SRC" -c user.name=Colleague -c user.email=c@example.invalid commit -q -m "feat: add div"
git -C "$SRC" switch -q master
cat > "$L/data/local/prs/calc/1.json" <<'EOF'
{"pr": {"id": 1, "url": "local://calc/pr/1"}, "title": "Add div", "body": "Adds div.", "branch": "CALC-90-div", "author": "colleague", "reviewers": ["me"], "state": "OPEN"}
EOF

echo "laptop root $L, worker root $W, run $KEY"
"$DAT" --root "$L" review calc 1 --on loop --package opus-light
"$DAT" --root "$L" serve --model haiku > "$L/data/e2e-review.log" 2>&1 &
SERVE=$!

DAEMON_PID=$W/data/worker/daemon.pid
is_state() { [ "$(state)" = "$1" ]; }
# The run's ctx is saved whole by each step: a poke is repeated until what it should cause shows.
poke() { sql "UPDATE issues SET ctx = json_set(ctx, '$.next_check', 0) WHERE key = ?" "$KEY"; }
has_event() { # <kind> [<json path> <value>]…: such an event of the run exists
  local q="SELECT 1 FROM events WHERE team_id = ? AND kind = ?" args=("$KEY" "$1"); shift
  # Compared as text: the values come as strings, and true is 1.
  while [ $# -ge 2 ]; do q+=" AND CAST(json_extract(json, '$1') AS TEXT) = ?"; args+=("$2"); shift 2; done
  [ -n "$(sql "$q" "${args[@]}")" ]
}
ev() { sql "SELECT json_extract(json, ?) FROM events WHERE team_id = ? AND kind = ? ORDER BY seq" "$2" "$KEY" "$1"; }
refs() { git -C "$SRC" for-each-ref --format='%(refname)' "refs/dat/$KEY/${1:-}"; }

# 1. Placed on the worker by --on.
[ "$(ev placed '$.machine')" = loop ] && [ "$(ev placed '$.reason')" = --on ] \
  || die "placed event: machine $(ev placed '$.machine'), reason $(ev placed '$.reason'); want loop, --on"
echo "1. placed on loop (--on)"

# 2. The first pass drafts a review.
wait_for "MY_REVIEW" 900 is_state MY_REVIEW
echo "2. MY_REVIEW"

# 3. One checkout, on the worker.
WT=$(ctx '$.worktree')
[[ $WT == "$W"/data/worktrees/* ]] || die "the review checkout $WT is not on the worker"
[ ! -e "$L/data/worktrees/$KEY" ] || die "the laptop has a checkout $L/data/worktrees/$KEY"
echo "3. checkout $WT on the worker, none on the laptop"

# 4. The pass is pinned on the laptop, and the worker's checkout is at the pin.
HEAD1=$(ctx '$.review.head')
[ "$(git -C "$SRC" rev-parse "refs/dat/$KEY/1/head")" = "$HEAD1" ] || die "refs/dat/$KEY/1/head is not ctx.review.head $HEAD1"
[ "$(git -C "$W/data/worktrees/$KEY" rev-parse HEAD)" = "$HEAD1" ] || die "the worker's checkout is not at $HEAD1"
[ "$HEAD1" = "$(git -C "$SRC" rev-parse CALC-90-div)" ] || die "ctx.review.head $HEAD1 is not the PR branch's tip"
echo "4. pass 1 pinned at $HEAD1 on the laptop and checked out on the worker"

# 5. Pass 1 is recorded; every job ran on the worker and streamed back.
has_event review_pass '$.gen' 1 || die "no review_pass event with gen 1"
JOBS=$(sql "SELECT DISTINCT job_id FROM events WHERE team_id = ? AND kind = 'job_started'" "$KEY")
[ -n "$JOBS" ] || die "no job_started events"
for job in $JOBS; do
  [ -s "$L/data/jobs/$job/stream.jsonl" ] || die "no transcript of $job under the laptop root"
  [ -s "$W/data/jobs/$job/stream.jsonl" ] || die "no transcript of $job under the worker root"
done
echo "5. review_pass gen 1; $(echo "$JOBS" | wc -l) job(s), each with a transcript on both roots"

# 6. No Claude token on the worker's disk. Token values go to grep in a 0600 file, never on a
# command line.
TOKENS=$(umask 077 && mktemp /tmp/dat-review-loopback-tokens.XXXXXX)
token_values > "$TOKENS" || true
[ -s "$TOKENS" ] || die "no token values read from $L/.env"
! grep -rqsF -f "$TOKENS" "$W/data" || die "a token reached the worker's disk"
rm -f "$TOKENS"; TOKENS=''
echo "6. no token under $W/data"

# 7. Post the team's drafts from the laptop.
FINDINGS=$(sql "SELECT json_array_length(ctx, '$.review.findings') FROM issues WHERE key = ?" "$KEY")
CARD=$(sql "SELECT id FROM inbox WHERE team_id = ? AND kind = 'pr_review' AND state = 'open'" "$KEY")
[ -n "$CARD" ] || die "no open pr_review inbox item"
"$DAT" --root "$L" answer "$CARD" post
wait_for "REVIEW_WATCH after posting" 120 is_state REVIEW_WATCH
POSTED=$L/data/local/prs/calc/1.review.jsonl
[ -s "$POSTED" ] || die "nothing posted to $POSTED ($FINDINGS finding(s) drafted; Haiku may have found nothing, rerun)"
# Posting is bound to the reviewed head: every posted line names pass 1's.
python3 - "$POSTED" "$HEAD1" <<'PY' || die "a posted line names no head or another head than $HEAD1"
import json, sys
sys.exit(0 if all(json.loads(l).get("head") == sys.argv[2] for l in open(sys.argv[1]) if l.strip()) else 1)
PY
echo "7. posted $(wc -l < "$POSTED") comment(s) on $HEAD1; REVIEW_WATCH"

# 8. Worker off, watch on: REVIEW_WATCH polls the PR from the laptop alone.
DAEMON=$(live_pid "$DAEMON_PID" "$W")
kill -9 "$DAEMON"
echo "8. killed the worker daemon (pid $DAEMON)"
NOW=$(date +%s)
polled() { local n; n=$(ctx '$.next_check'); [ "${n:-0}" -gt "$NOW" ] || { poke; return 1; }; }
wait_for "a watch step with the worker off" 60 polled
sleep 30
is_state REVIEW_WATCH || die "state $(state) after a watch step with the worker off; want REVIEW_WATCH"
! has_event state '$.to' WAITING_HOST || die "the run entered WAITING_HOST"
echo "   still REVIEW_WATCH 30 s after a watch step, never WAITING_HOST"

# 9. An incremental pass after a new commit; the pipe restarts the daemon.
git -C "$SRC" switch -q CALC-90-div
cat > "$SRC/src/div.js" <<'EOF'
function div(a, b) {
  if (b === 0) throw new RangeError('division by zero');
  return a / b;
}

module.exports = { div };
EOF
git -C "$SRC" -c user.name=Colleague -c user.email=c@example.invalid commit -q -am "fix: guard div by zero"
git -C "$SRC" switch -q master
updated() { has_event pr_updated || { poke; return 1; }; }
wait_for "pr_updated" 60 updated
pass2() { has_event review_pass '$.gen' 2 '$.incremental' 1; }
wait_for "review_pass gen 2, incremental" 900 pass2
wait_for "MY_REVIEW after pass 2" 900 is_state MY_REVIEW
[ -z "$(refs 1/)" ] || die "pass 1's refs remain: $(refs 1/)"
[ "$(git -C "$SRC" rev-parse "refs/dat/$KEY/2/since")" = "$HEAD1" ] || die "refs/dat/$KEY/2/since is not pass 1's head $HEAD1"
pid_on "$DAEMON_PID" "$W" >/dev/null || die "no worker daemon running after pass 2"
echo "9. pr_updated, incremental pass 2 since $HEAD1, MY_REVIEW; pass 1's refs gone"

# 10. The PR merges: the run ends and its checkout and refs are cleaned up.
python3 - "$L/data/local/prs/calc/1.json" <<'PY'
import json, sys
p = sys.argv[1]; rec = json.load(open(p)); rec["state"] = "MERGED"; json.dump(rec, open(p, "w"))
PY
CARD=$(sql "SELECT id FROM inbox WHERE team_id = ? AND kind = 'pr_review' AND state = 'open'" "$KEY")
[ -n "$CARD" ] || die "no open pr_review inbox item after pass 2"
"$DAT" --root "$L" answer "$CARD" skip # MY_REVIEW waits for an answer; the watch sees the merge
done_() { is_state DONE || { is_state REVIEW_WATCH && poke; return 1; }; }
wait_for "DONE" 120 done_
cleaned() {
  [ -z "$(sql "SELECT 1 FROM cleanup WHERE key = ?" "$KEY")" ] && [ ! -e "$W/data/worktrees/$KEY" ] && [ -z "$(refs)" ]
}
wait_for "the cleanup of $KEY (row, worker checkout, refs)" 120 cleaned
echo "10. DONE; no cleanup row, no checkout on the worker, no refs/dat/$KEY/"

echo "PASS: review on loop: 2 passes, posted, cleaned up"
