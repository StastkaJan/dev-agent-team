#!/usr/bin/env bash
# LAN workers, Plan 4 acceptance (spec 2026-10-27-lan-workers-design.md §7.3, §9): `dat worker
# check`, `setup` (twice: the second finds nothing to do) and `status` against the
# dat-poc-worker container over real ssh (127.0.0.1:2222, a `command:` transport); `dat stack ls`
# and `dat doctor` naming it; and screenshots of Settings → Workers fed with the JSON these
# commands printed (the app's bridge mocked, per the dat-ui-screenshot skill). No agent jobs.
#
# It runs only with DAT_WORKER_SETUP=1, in one of two modes:
# - default (check): both setup runs use `--images check`, so nothing is built. The container
#   shares this machine's Docker, whose dat/box, dat/egress, dat/proxy, dat/mcp,
#   dat/agent-base and dat/agent-playwright a running `dat serve` may use; an out-of-date image
#   is only a `warn` step. The script records the six image ids first and fails if any changed.
# - DAT_WORKER_SETUP_BUILD=1 as well (build): the first setup builds what is missing or out of
#   date, which retags those six names on this machine's Docker too (same Dockerfiles; the
#   previous images stay by id; a retagged dat/mcp recreates this machine's `dat-mcp` gateway
#   once no MCP job runs); the second must find every image up to date.
#
# The laptop side is a temp root (/tmp/dat-setup-laptop.*) with links to this checkout's bundle
# and its own config/local/e2e (worker `poc`). This checkout's config/, DB and `dat serve` are
# not touched. The worker (controller-owned): container dat-poc-worker, sshd on 127.0.0.1:2222,
# this checkout's target/debug at /opt/dat (`dat` on PATH), the Docker socket, and /tmp/dat-poc-worker
# at the same path inside, on a nosuid,nodev mount. Only a worker daemon this run started is
# stopped at the end.
set -euo pipefail
if [ "${DAT_WORKER_SETUP:-}" != 1 ]; then
  echo "skipped: set DAT_WORKER_SETUP=1 (dat worker check, setup --images check and status on the dat-poc-worker container; add DAT_WORKER_SETUP_BUILD=1 to build dat's six images on this machine's Docker)"
  exit 0
fi
cd "$(dirname "$0")/.."
ROOT=$PWD
unset DAT_ROOT
export CARGO_HOME=${CARGO_HOME:-/tmp/dat-cargo-home} DAT_PROFILE=e2e
DAT=$ROOT/target/debug/dat
W=${DAT_WORKER_ROOT:-/tmp/dat-poc-worker}
POC=${DAT_POC_DIR:-/tmp/dat-poc}
SSH_HOST=${DAT_WORKER_SSH_HOST:-$(id -un)@127.0.0.1}
SSH_PORT=${DAT_WORKER_SSH_PORT:-2222}
SSH=(ssh -i "$POC/id_poc" -o "UserKnownHostsFile=$POC/known_hosts" -o BatchMode=yes -o ConnectTimeout=10 -p "$SSH_PORT" -- "$SSH_HOST")
SHOT=${DAT_PW_SHOT:-/tmp/pw/workers-accept-shot.mjs}
OUT=${DAT_WORKER_SETUP_OUT:-/tmp/dat-worker-setup}
if [ "${DAT_WORKER_SETUP_BUILD:-}" = 1 ]; then MODE=build; else MODE=check; fi
L='' VITE='' DAEMON_BEFORE=''

die() { echo "FAIL: $*" >&2; exit 1; }
ok() { echo "ok: $*"; }
wssh() { "${SSH[@]}" "$@"; }
py() { python3 -I -c "$1" "${@:2}"; }
# The worker's daemon: `$1` (true or kill) runs on its pid only if that process lives and its
# command line names $W (a killed daemon leaves its pid file behind).
on_daemon() {
  wssh "p=\$(cat '$W/data/worker/daemon.pid' 2>/dev/null) && case \$p in *[!0-9]*|'') exit 1;; esac \
    && tr '\\0' '\\n' < /proc/\$p/cmdline 2>/dev/null | grep -qxF -- '$W' && $1 \$p" 2>/dev/null
}
stop_daemon() { on_daemon kill || true; }
cleanup() {
  if [ -n "$VITE" ]; then kill "$VITE" 2>/dev/null || true; fi
  # Only a daemon this run started goes.
  if [ "$DAEMON_BEFORE" = no ]; then stop_daemon; fi
  if [ -n "$L" ]; then rm -rf "$L"; fi
}
trap cleanup EXIT
image_ids() { for i in dat/box dat/egress dat/proxy dat/mcp dat/agent-base dat/agent-playwright; do echo "$i $(docker image inspect -f '{{.Id}}' "$i" 2>/dev/null || echo -)"; done; }
chromium_found() {
  [ -n "${CHROME:-}" ] && [ -x "$CHROME" ] && return 0
  ls "$HOME"/.cache/ms-playwright/chromium-*/chrome-linux64/chrome >/dev/null 2>&1 && return 0
  [ -x /usr/bin/chromium-browser ]
}

[ "$W" = /tmp/dat-poc-worker ] || die "DAT_WORKER_ROOT=$W is not the PoC's /tmp/dat-poc-worker"
[ -r "$POC/id_poc" ] && [ -r "$POC/known_hosts" ] || die "$POC/id_poc and $POC/known_hosts (the PoC's key and host key) are missing"
wssh true || die "ssh -p $SSH_PORT $SSH_HOST failed: is dat-poc-worker running?"
[ -f "$SHOT" ] || die "$SHOT is missing: write it as plan 2026-10-27-lan-workers-4-app-cli.md, Task 8 Step 1 shows, with a Chromium fallback (scratch, not in the repo; or set DAT_PW_SHOT)"
[ -d "$(dirname "$SHOT")/node_modules/playwright-core" ] || die "playwright-core is missing: cd $(dirname "$SHOT") && npm i playwright-core"
chromium_found || die "no Chromium: set CHROME, install a Playwright Chromium in ~/.cache/ms-playwright, or /usr/bin/chromium-browser"
! ss -ltn | grep -q ':5199 ' || die "port 5199 is taken"
if on_daemon true; then DAEMON_BEFORE=yes; else DAEMON_BEFORE=no; fi
echo "worker daemon already running: $DAEMON_BEFORE (only one this run starts is stopped)"
mkdir -p "$OUT"
rm -f "$OUT"/*.json "$OUT"/*.jsonl "$OUT"/*.png "$OUT"/*.txt
IDS_BEFORE=$(image_ids)

cargo build -q -p dat -p dat-proxy -p dat-mcp
HERE=$("$DAT" --version)
[ "$(wssh 'dat --version')" = "$HERE" ] || die "the worker's dat isn't this build ($HERE): its /opt/dat must be this checkout's target/debug"

L=$(mktemp -d /tmp/dat-setup-laptop.XXXXXX)
for d in profiles prompts schemas packages images; do ln -s "$ROOT/$d" "$L/$d"; done
mkdir -p "$L/config/local/e2e"
cp "$ROOT/config/agents.yaml" "$L/config/agents.yaml"
echo e2e > "$L/config/active_profile"
cat > "$L/config/local/e2e/profile.yaml" <<EOF
# Plan 4 acceptance: the PoC worker over a command: transport.
workers:
  poc:
    root: $W
    jobs: 2
    command: [ssh, -i, $POC/id_poc, -o, UserKnownHostsFile=$POC/known_hosts, -o, BatchMode=yes, -o, ConnectTimeout=10, -p, "$SSH_PORT", --, $SSH_HOST, dat, --root, $W, worker, rpc]
EOF
d() { "$DAT" --root "$L" "$@"; }

# 1. Test connection.
d worker check --json poc > "$OUT/check.json"
py 'import json,sys; v=json.load(open(sys.argv[1])); c={x["name"]: x for x in v["checks"]}
assert c["Connection"]["ok"], c["Connection"]; assert c["dat"]["ok"] and not c["dat"].get("warn"), c["dat"]' "$OUT/check.json" \
  || die "check: $(cat "$OUT/check.json")"
ok "dat worker check: connection and $HERE"

# 2. Set up, then again: the second run changes nothing. In check mode neither run builds.
# Each run: no step fails, it ends ok, and nothing that runs carries `sudo`.
SETUP_OK='import json,sys; L=[json.loads(l) for l in open(sys.argv[1])]
fails=[x for x in L if x.get("state")=="fail"]; assert not fails, fails; assert L[-1]=={"done": True, "ok": True}, L[-1]
assert not any("sudo " in json.dumps(x) for x in L if x.get("state") in ("run","ok"))
if sys.argv[2]=="check":
    assert not any("log" in x for x in L), "check mode built something"
    for x in L:
        if x.get("step","").startswith("image "): assert x["state"]=="warn" or (x["state"]=="ok" and x["detail"]=="up to date"), x'
d worker setup --json --images "$MODE" poc > "$OUT/setup-1.jsonl" || true
py "$SETUP_OK" "$OUT/setup-1.jsonl" "$MODE" \
  || die "setup: $(grep -E '"fail"|"done"' "$OUT/setup-1.jsonl" || tail -n 3 "$OUT/setup-1.jsonl")"
ok "dat worker setup --images $MODE: no step fails ($(py 'import json,sys; L=[json.loads(l) for l in open(sys.argv[1])]
print(", ".join(x["step"]+" "+x["state"] for x in L if x.get("step","").startswith("image ")))' "$OUT/setup-1.jsonl"))"
d worker setup --json --images "$MODE" poc > "$OUT/setup-2.jsonl" || true
py "$SETUP_OK" "$OUT/setup-2.jsonl" "$MODE" || die "setup again: $(cat "$OUT/setup-2.jsonl")"
py 'import json,sys; L=[json.loads(l) for l in open(sys.argv[1])]
last={x["step"]: x for x in L if "step" in x}
assert last["dat"]["state"]=="ok" and "copied" not in last["dat"]["detail"], last["dat"]
if sys.argv[2]=="build":
    for i in ["dat/box","dat/egress","dat/proxy","dat/mcp","dat/agent-base","dat/agent-playwright"]: assert last["image "+i]["detail"]=="up to date", last["image "+i]
    assert not any("log" in x for x in L), "something was built again"' "$OUT/setup-2.jsonl" "$MODE" \
  || die "setup is not idempotent: $(cat "$OUT/setup-2.jsonl")"
ok "dat worker setup again: dat not copied$([ "$MODE" = build ] && echo ', every image up to date, nothing built')"

# 3. Live status.
d worker status --json > "$OUT/status.json"
py 'import json,sys; v=json.load(open(sys.argv[1]))[0]; c=v["capacity"]
assert v["name"]=="poc" and v["reachable"] and v.get("rtt_ms") is not None, v
assert c["docker"] and c["sysbox"], c
assert set(c["images"])=={"dat/box","dat/egress","dat/proxy","dat/mcp","dat/agent-base","dat/agent-playwright"}, c["images"]
if sys.argv[2]=="build": assert all(c["images"].values()), c["images"]
assert all(x["ok"] for x in c["checks"]), [x for x in c["checks"] if not x["ok"]]' "$OUT/status.json" "$MODE" \
  || die "status: $(cat "$OUT/status.json")"
ok "dat worker status: $(d worker status | cut -c1-200)"

# 4. stack ls and doctor name the worker.
d stack ls > "$OUT/stack-ls.txt"
grep -q '^poc: budget ' "$OUT/stack-ls.txt" || die "stack ls: $(cat "$OUT/stack-ls.txt")"
d doctor > "$OUT/doctor.txt" || true
grep -Eq '^ok +Worker poc ' "$OUT/doctor.txt" || die "doctor: $(grep 'Worker' "$OUT/doctor.txt" || cat "$OUT/doctor.txt")"
ok "stack ls and doctor list worker poc: $(grep '^poc: budget ' "$OUT/stack-ls.txt")"

# 5. Settings → Workers with this live data (the app's bridge mocked with it).
echo '{}' | d settings --action workers > "$OUT/workers.json"
py 'import json,sys; o=sys.argv[1]
json.dump({"workers": json.load(open(o+"/workers.json")), "status": json.load(open(o+"/status.json")), "check": json.load(open(o+"/check.json"))}, open(o+"/ui.json","w"))' "$OUT"
(cd "$ROOT/app" && exec npx vite --port 5199 --strictPort) > "$OUT/vite.log" 2>&1 &
for _ in $(seq 60); do ss -ltn | grep -q ':5199 ' && break; sleep 1; done
VITE=$(ss -ltnp | grep ':5199 ' | sed -n 's/.*pid=\([0-9]*\).*/\1/p' | head -n1)
[ -n "$VITE" ] || die "vite did not listen on 5199: $(tail -n 5 "$OUT/vite.log")"
node "$SHOT" "$OUT/ui.json" "$OUT"
[ -s "$OUT/workers-dark.png" ] && [ -s "$OUT/workers-light.png" ] || die "no screenshots"
ok "screenshots: $OUT/workers-dark.png $OUT/workers-light.png (read them: poc reachable, its checks under the row)"

IDS_AFTER=$(image_ids)
echo "images before (by id):"
echo "$IDS_BEFORE"
echo "images after (by id):"
echo "$IDS_AFTER"
if [ "$MODE" = check ]; then
  [ "$IDS_BEFORE" = "$IDS_AFTER" ] || die "check mode changed an image on this machine's Docker"
  ok "check mode: dat's six images unchanged"
fi
echo "PASS"
