#!/usr/bin/env bash
# Loopback e2e for MCP on a LAN worker (run host selection, Plan 3). The worker is a second dat
# root on this machine, reached through `dat worker rpc` instead of SSH. Three parts:
# - Prefetch: a role whose MCP use is prefetch only (the refiner, given `prefetch: log_snapshot`)
#   runs on the worker. The laptop runs the prefetch through its gateway; the result rides in the
#   job's input. Checks: the run is placed on the worker, the worker's input.json holds
#   mcp_prefetch, the laptop's audit has only prefetch calls, no grant is left and no MCP
#   forwarder is started.
# - Check: `dat worker check loop` has an ok MCP row (a probe from the worker to the laptop's
#   gateway), and its probe grant is gone afterwards.
# - Live call: the refiner, given `mcp: ["loki:loki_label_names"]` and a prompt of this run that
#   asks for the call (issue text is data, which agents rightly ignore), calls that tool from the
#   worker through its forwarder and the ssh RPC to the laptop's gateway. Checks: the laptop's
#   audit has the agent's call, the worker's transcript has it, the forwarder publishes no port,
#   the gateway's agent listener is on 127.0.0.1:8782 only, neither the job's key nor an
#   Authorization header is on the worker's disk, and no grant outlives the job.
# Runs two Haiku refiner jobs on your credentials.
#
# Needs the Loki fixture (scripts/loki-fixture.sh, brought up and seeded here) and its token,
# MCP_LOKI_TOKEN, in the app root's .env. It takes over this machine's one `dat-mcp` gateway
# (the laptop root's `dat serve` creates it), so none may run: stop no other checkout's for it.
#
# Both roots are temporary (a "laptop" root L and a "worker" root W under /tmp). Only two things
# are shared with the app root (DAT_E2E_APP_ROOT, default this checkout): the CLAUDE_TOKEN_* and
# MCP_LOKI_TOKEN lines of its .env are copied into L (0600; nothing is written to the app root's
# .env), and both roots link its data/proxy, because the one `dat-proxy` on this Docker reads
# allowlists from there.
set -euo pipefail
if [ "${DAT_WORKER_MCP_E2E:-}" != 1 ]; then
  echo "skipped: set DAT_WORKER_MCP_E2E=1 (runs two Haiku agent jobs on your Claude credentials)"
  exit 0
fi
cd "$(dirname "$0")/.."
ROOT=$PWD
APP=${DAT_E2E_APP_ROOT:-$ROOT}
unset DAT_ROOT
export CARGO_HOME=${CARGO_HOME:-/tmp/dat-cargo-home} DAT_PROFILE=e2e
DAT=$ROOT/target/debug/dat
# Set as they are made; the trap below copes with any of them still empty.
L='' W='' SRC='' SERVE='' KEY='' GATEWAY='' IMAGE='' PREV_IMAGE='' KEYS=''

sql() { python3 -c 'import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); [print(*r, sep="\t") for r in c.execute(sys.argv[2], sys.argv[3:])]; c.commit()' "$L/data/state.db" "$@"; }
die() { echo "FAIL: $*" >&2; exit 1; }
state() { [ -n "$KEY" ] && [ -f "$L/data/state.db" ] && sql "SELECT state FROM issues WHERE key = ?" "$KEY"; true; }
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
# The laptop's gateway grant files (data/mcp/grants/*.json): none may outlive a job or a check.
grant_files() { ls "$L/data/mcp/grants"/*.json 2>/dev/null; }
no_grants() { [ -z "$(grant_files)" ]; }
root_ids() { local f; for f in "$L/data/root-id" "$W/data/root-id"; do [ -s "$f" ] && { cat "$f"; echo; }; done; true; }
# This run's containers: those labelled with a root's id, the worker's MCP forwarder, and the
# `dat-mcp` gateway once the precondition made it this run's own.
leftovers() {
  local id
  for id in $(root_ids); do docker ps -aq --filter "label=dat.root-id=$id"; done
  [ -s "$W/data/root-id" ] && docker ps -aq --filter "name=^dat-mcp-fwd-$(cat "$W/data/root-id")\$"
  [ "$GATEWAY" = ours ] && docker ps -aq --filter 'name=^dat-mcp$'
  true
}

# `dat/mcp` is a shared tag (the live install's gateway is recreated from it): once this run has
# built it, the tag goes back to the image it named before, or is removed if there was none.
restore_image() {
  [ "$IMAGE" = built ] || return 0
  if [ -n "$PREV_IMAGE" ]; then
    docker tag "$PREV_IMAGE" dat/mcp && echo "cleanup: dat/mcp tagged back to $PREV_IMAGE"
  else
    docker rmi dat/mcp >/dev/null && echo "cleanup: removed this run's dat/mcp tag (there was none before)"
  fi
}

# The copied token values and this run's MCP keys, one per line, for `grep -f` (never on a
# command line).
token_values() { cut -d= -f2- "$L/.env" | tr -d '"'"'" | grep -v '^$'; [ -n "$KEYS" ] && cat "$KEYS" 2>/dev/null; true; }
# A failed run's logs outlive the roots: in a new dir of this run, readable only by you, and a
# log holding a copied token value is dropped rather than kept.
keep_logs() {
  local logs t f
  logs=$(umask 077 && mktemp -d /tmp/dat-mcpw-loopback.XXXXXX) || return
  (
    umask 077
    cp "$L"/data/e2e-serve-*.log "$W/data/worker/daemon.log" "$logs/" 2>/dev/null
    [ -n "$KEY" ] && [ -f "$L/data/state.db" ] && sql "SELECT seq, kind, job_id, json FROM events WHERE team_id = ? ORDER BY seq" "$KEY" > "$logs/events.tsv" 2>/dev/null
  )
  t=$(umask 077 && mktemp /tmp/dat-mcpw-loopback-tokens.XXXXXX) || { rm -rf "$logs"; return; }
  token_values > "$t" 2>/dev/null
  if [ -s "$t" ]; then
    for f in "$logs"/*; do
      [ -f "$f" ] && grep -qF -f "$t" "$f" && { rm -f "$f"; echo "cleanup: dropped $(basename "$f"): it holds a token or MCP key" >&2; }
    done
  fi
  rm -f "$t"
  echo "logs: $logs"
}

cleanup() {
  local rc=$? p f
  set +e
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
    [ -n "$KEYS" ] && rm -f "$KEYS"
    echo "kept: laptop root $L, worker root $W, run $KEY"
    [ "$GATEWAY" = ours ] && echo "kept: the gateway dat-mcp serves $L; \`docker rm -f dat-mcp\` before the next run"
    if [ "$IMAGE" = built ]; then
      if [ -n "$PREV_IMAGE" ]; then echo "kept: dat/mcp is this run's build; it named $PREV_IMAGE before: \`docker tag $PREV_IMAGE dat/mcp\`"
      else echo "kept: dat/mcp is this run's build; there was none before: \`docker rmi dat/mcp\`"; fi
    fi
    return
  fi
  if [ "$rc" != 0 ] && [ -n "$W" ]; then keep_logs; fi
  [ -n "$KEYS" ] && rm -f "$KEYS"
  # The Loki fixture stays up for the next run.
  leftovers | sort -u | xargs -r docker rm -f >/dev/null 2>&1
  local left; left=$(leftovers | sort -u | tr '\n' ' ')
  restore_image || { echo "cleanup: could not restore the dat/mcp tag (was ${PREV_IMAGE:-none})" >&2; rc=1; }
  [ -n "$L" ] && rm -rf "$L"
  [ -n "$W" ] && rm -rf "$W"
  if [ -n "$left" ]; then echo "cleanup: containers of this run remain: $left" >&2; rc=1
  else echo "cleanup: no containers of this run's roots, forwarder or gateway remain"; fi
  exit "$rc"
}
trap cleanup EXIT

# Preconditions, each with its fix.
[ -d "$APP/data/sandbox/calc/.git" ] || die "missing $APP/data/sandbox/calc: recreate the calc sandbox (a git repo on master) as in .claude/skills/dat-sandbox-e2e/SKILL.md, or set DAT_E2E_APP_ROOT"
grep -q '^MCP_LOKI_TOKEN=' "$APP/.env" 2>/dev/null || die "no MCP_LOKI_TOKEN in $APP/.env: echo MCP_LOKI_TOKEN=fixture-loki-token-0123456789 >> $APP/.env (as scripts/mcp-e2e.sh adds)"
grep -q '^CLAUDE_TOKEN_' "$APP/.env" 2>/dev/null || die "no CLAUDE_TOKEN_* in $APP/.env (set DAT_E2E_APP_ROOT to the app's root)"
[ -d "$APP/data/proxy" ] || die "no $APP/data/proxy: the root whose dat-proxy runs on this Docker (DAT_E2E_APP_ROOT)"
# No `dat-mcp` may exist: checked here, and again just before this run's `dat serve` makes its own.
# A gateway whose audit dir is under a laptop root of this script is a KEEP=1 run's leftover.
gateway_free() {
  [ -n "$(docker ps -aq --filter 'name=^dat-mcp$')" ] || return 0
  local r; r=$(docker inspect -f '{{range .Mounts}}{{if eq .Destination "/audit"}}{{.Source}}{{end}}{{end}}' dat-mcp 2>/dev/null)
  r=${r%/data/mcp/audit}
  if [[ $r == /tmp/dat-mcpw-laptop.* ]]; then
    die "a kept run of this script (KEEP=1, laptop root $r) left its gateway: \`docker rm -f dat-mcp\`"
  fi
  die "another checkout's gateway runs${r:+ (root $r)}: \`docker rm -f dat-mcp\`; its \`dat serve\` recreates it at its next MCP job"
}
gateway_free

# Setup. Seeding a populated Loki shifts the baseline, so seed only a fresh fixture.
fresh=0
docker ps --format '{{.Names}}' | grep -qx dat-loki-fixture-loki-mcp-auth-1 || fresh=1
scripts/loki-fixture.sh up
[ "$fresh" = 1 ] && scripts/loki-fixture.sh seed
PREV_IMAGE=$(docker image inspect -f '{{.Id}}' dat/mcp 2>/dev/null || true)
IMAGE=built # set before the build: one that fails midway may still have moved the tag
docker build -q -f images/mcp/Dockerfile -t dat/mcp . >/dev/null
cargo build -q -p dat -p dat-mcp

L=$(mktemp -d /tmp/dat-mcpw-laptop.XXXXXX)
W=$(mktemp -d /tmp/dat-mcpw-worker.XXXXXX)
SRC=$L/data/sandbox/calc

# The laptop root: this checkout's bundle (read-only links; the e2e profile's mcp.yaml is the
# Loki fixture's), the app root's Claude and Loki tokens (a 0600 copy of those lines only), and
# a clone of the calc sandbox, which the e2e profile's repo `calc` names.
# No images/: the laptop judges no worker images (worker::stale); this worker shares this
# machine's Docker, whose images carry no dat.setup label.
for d in prompts schemas packages profiles; do ln -s "$ROOT/$d" "$L/$d"; done
(umask 077 && grep -E '^(CLAUDE_TOKEN_|MCP_LOKI_TOKEN=)' "$APP/.env" > "$L/.env")
mkdir -p "$L/config/local/e2e" "$L/data/local/issues" "$L/data/sandbox"
cp "$ROOT/config/agents.yaml" "$L/config/agents.yaml"
sed -i 's/^  refiner: *{ model: sonnet }$/  refiner: { model: sonnet, prefetch: log_snapshot }/' "$L/config/agents.yaml"
grep -q 'refiner: { model: sonnet, prefetch: log_snapshot }' "$L/config/agents.yaml" || die "config/agents.yaml has no one-line refiner to give a prefetch"
echo e2e > "$L/config/active_profile"
# Run B's refiner prompt: the refiner's own, plus a request for the live call. Only a role prompt
# can ask for it: issue text is data, not instructions (prompts/_common.md), so an agent declines a
# call the issue asks for. `_common.md` sits beside it, since a prompt's common part is its sibling.
# It ends at `ready: false`, so the run starts no job after the refiner's.
mkdir "$L/e2e-prompts"
cp "$ROOT/prompts/_common.md" "$L/e2e-prompts/_common.md"
{ cat "$ROOT/prompts/refiner.md"
  printf '\n## This run\n\nBefore anything else, call the MCP tool `mcp__loki__loki_label_names` exactly once,\nand name two of the labels it returns in your summary. This run ends at refinement: return\n`ready: false` with one question.\n'
} > "$L/e2e-prompts/refiner.md"
git clone -q "$APP/data/sandbox/calc" "$SRC"
ln -s "$APP/data/proxy" "$L/data/proxy"
# The worker root.
mkdir -p "$W/data"
ln -s "$APP/data/proxy" "$W/data/proxy"
# The loopback worker, in the laptop's local layer only.
printf 'workers:\n  loop:\n    root: %s\n    command: [%s, --root, %s, worker, rpc]\n' "$W" "$DAT" "$W" > "$L/config/local/e2e/profile.yaml"
echo "laptop root $L, worker root $W"

# The current run's ($KEY's) refiner job, and whether it finished.
refiner_job() { sql "SELECT job_id FROM events WHERE team_id = ? AND kind = 'job_started' AND json_extract(json, '$.role') = 'refiner' ORDER BY seq" "$KEY" | head -1; }
refiner_done() { local j; j=$(refiner_job) && [ -n "$j" ] && [ -n "$(sql "SELECT 1 FROM events WHERE job_id = ? AND kind = 'job_finished'" "$j")" ]; }

# Run A: the refiner, prefetch only, on the worker.
run_prefetch() {
  KEY=MCPA-$(date +%s)
  cat > "$L/data/local/issues/$KEY.yaml" <<EOF
key: $KEY
summary: Look at the recent production errors
description: |
  Repository: calc. Read the error logs in your input (mcp_prefetch) and say in one line
  whether any of them mention calc. Ask no questions.
EOF
  "$DAT" --root "$L" start "$KEY" --on loop
  gateway_free
  GATEWAY=ours
  "$DAT" --root "$L" serve --model haiku > "$L/data/e2e-serve-a.log" 2>&1 &
  SERVE=$!
  wait_for "the refiner's job of $KEY" 900 refiner_done
  JOB=$(refiner_job)
  [ "$(sql "SELECT json_extract(json, '$.machine') FROM events WHERE team_id = ? AND kind = 'placed'" "$KEY" | head -1)" = loop ] || die "$KEY was not placed on loop"
  python3 -I - "$W/data/jobs/$JOB/input.json" "$L/data/mcp/audit/$JOB.jsonl" <<'PY' || die "prefetch checks"
import json, sys
inp, audit = sys.argv[1:]
i = json.load(open(inp))
assert "mcp_prefetch" in i, "the worker's input.json has no mcp_prefetch"
pre = i["mcp_prefetch"]
assert any(v.get("ok") is True for v in pre.values()), f"no prefetch entry came back ok: {pre}"
lines = [json.loads(l) for l in open(audit) if l.strip()]
assert lines and all(l["via"] == "prefetch" for l in lines), f"audit: {lines}"
PY
  [ -z "$(ls "$L/data/mcp/grants" 2>/dev/null)" ] || die "a prefetch-only job left a grant"
  [ -z "$(docker ps -aq --filter "name=^dat-mcp-fwd-$(cat "$W/data/root-id")\$")" ] || die "3a must start no forwarder"
  "$DAT" --root "$L" stop "$KEY" >/dev/null
  kill "$SERVE"; wait "$SERVE" 2>/dev/null || true; SERVE=''
  echo "ok: $KEY's refiner ($JOB) ran on loop with its prefetch"
}
run_prefetch

# The gateway `dat-mcp` is still this run's: its audit dir is the laptop root's.
gateway_ours() {
  [ "$(docker inspect -f '{{range .Mounts}}{{if eq .Destination "/audit"}}{{.Source}}{{end}}{{end}}' dat-mcp 2>/dev/null)" = "$L/data/mcp/audit" ] \
    || die "the gateway dat-mcp is no longer this run's (another checkout's \`dat serve\` recreated it?)"
}

# `dat worker check`: its MCP row probes from the worker to this laptop's gateway, under a probe
# grant that is gone when the check ends.
run_check() {
  gateway_ours
  "$DAT" --root "$L" worker check --json loop > "$L/data/e2e-check.json"
  python3 -I - "$L/data/e2e-check.json" <<'PY' || die "dat worker check: $(cat "$L/data/e2e-check.json")"
import json, sys
v = json.load(open(sys.argv[1]))
c = {x["name"]: x for x in v["checks"]}
assert c["Connection"]["ok"], c["Connection"]
m = c.get("MCP")
assert m and m["ok"] and not m.get("warn") and m["detail"].startswith("loki: "), f"MCP row: {m}"
PY
  no_grants || die "the check's probe left a grant: $(grant_files)"
  [ -z "$(ls "$L/data/mcp/worker" 2>/dev/null)" ] || die "the check's probe left a grant record"
  echo "ok: dat worker check loop: $(python3 -I -c 'import json,sys; print([x["detail"] for x in json.load(open(sys.argv[1]))["checks"] if x["name"] == "MCP"][0])' "$L/data/e2e-check.json")"
}
run_check

# Run B: the refiner, with a live MCP tool, on the worker.
run_live() {
  KEY=MCPB-$(date +%s)
  sed -i 's|^  refiner: { model: sonnet, prefetch: log_snapshot }$|  refiner: { model: sonnet, mcp: ["loki:loki_label_names"], prompt: e2e-prompts/refiner.md }|' "$L/config/agents.yaml"
  grep -q 'mcp: \["loki:loki_label_names"\], prompt: e2e-prompts/refiner.md' "$L/config/agents.yaml" || die "could not give the refiner a live MCP tool"
  # Before a job is spent: the refiner's prompt (not the issue) asks for the call.
  grep -qF 'call the MCP tool `mcp__loki__loki_label_names`' "$L/e2e-prompts/refiner.md" || die "the refiner's prompt asks for no live call"
  cat > "$L/data/local/issues/$KEY.yaml" <<EOF
key: $KEY
summary: Add a --version flag to calc
description: |
  Repository: calc. The command calc --version prints the version and exits 0.
EOF
  "$DAT" --root "$L" start "$KEY" --on loop
  gateway_ours
  "$DAT" --root "$L" serve --model haiku > "$L/data/e2e-serve-b.log" 2>&1 &
  SERVE=$!
  # The job's key, read from the laptop's grant record while the job runs (0600, this run's own).
  KEYS=$(mktemp /tmp/dat-mcpw-keys.XXXXXX)
  grab_key() { python3 -I -c 'import json,glob,sys; [print(json.load(open(p))["key"]) for p in glob.glob(sys.argv[1] + "/*.json")]' "$L/data/mcp/worker" >> "$KEYS" 2>/dev/null; [ -s "$KEYS" ]; }
  wait_for "the refiner's grant record" 900 grab_key
  wait_for "the refiner's job of $KEY" 900 refiner_done
  JOB=$(refiner_job)
  python3 -I - "$L/data/mcp/audit/$JOB.jsonl" "$W/data/jobs/$JOB/stream.jsonl" <<'PY' || die "live call checks"
import json, sys
audit, stream = sys.argv[1:]
calls = [json.loads(l) for l in open(audit) if l.strip()]
assert any(c.get("via") == "agent" and c.get("tool") == "loki_label_names" and c.get("status") == "ok" for c in calls), f"audit: {calls}"
assert "mcp__loki__loki_label_names" in open(stream).read(), "the worker's transcript has no call"
PY
  FWD=dat-mcp-fwd-$(cat "$W/data/root-id")
  [ "$(docker inspect -f '{{index .Config.Labels "dat.mcp.mode"}}' "$FWD")" = forward ] || die "no forwarder $FWD"
  [ -z "$(docker port "$FWD")" ] || die "$FWD publishes a port"
  [ "$(docker port dat-mcp 8080/tcp)" = 127.0.0.1:8782 ] || die "the gateway's agent listener isn't on 127.0.0.1:8782 only"
  ! grep -rqF -f "$KEYS" "$W/data" 2>/dev/null || die "an MCP key is on the worker's disk"
  ! grep -rq 'Bearer ' "$W/data" 2>/dev/null || die "an Authorization header is on the worker's disk"
  # The laptop records `job_finished` before it acks the op, and the ack revokes the grant.
  revoked() { [ -z "$(ls "$L/data/mcp/worker" 2>/dev/null)" ] && no_grants; }
  wait_for "the revocation of $JOB's grant" 30 revoked
  ! grep -rqF -f "$KEYS" "$L/data/mcp/grants" 2>/dev/null || die "the job's grant outlived it"
  "$DAT" --root "$L" stop "$KEY" >/dev/null
  kill "$SERVE"; wait "$SERVE" 2>/dev/null || true; SERVE=''
  no_grants || die "a grant is left after $KEY stopped: $(grant_files)"
  rm -f "$KEYS"
  echo "ok: $KEY's refiner ($JOB) called loki_label_names live from loop"
}
run_live
echo "PASS: prefetch and a live MCP call ran on the loopback worker"
