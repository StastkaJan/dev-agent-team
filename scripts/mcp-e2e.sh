#!/usr/bin/env bash
# MCP gateway e2e: Loki fixture + dat/mcp image, then either the gateway tests or a real
# `dat run log_checker --input '{}'` against the fixture.
#
# IMPORTANT: run from the checkout whose `dat serve` / dat-proxy is live. The run creates the real
# `dat-mcp` container and grants through that proxy's allow dir (data/proxy/allow of THIS checkout).
# There is one global `dat-mcp` container and gateway config per machine: full mode rewrites the
# live gateway's config (data/mcp/etc/ of this checkout). From a second checkout the gateway's
# /reload answers 401 (different host token), so full mode fails there.
#
# Usage:
#   scripts/mcp-e2e.sh --gateway-tests   run only the loki_fixture gateway test (host -> fixture proxy IP)
#   scripts/mcp-e2e.sh                   full run: DAT_PROFILE=e2e dat run log_checker, then assertions
#
# Both modes bring the fixture up (and seed it when empty). Full mode also builds dat/mcp and
# appends MCP_LOKI_TOKEN to .env when absent (it prints what it adds). Gateway tests skip that.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
token=fixture-loki-token-0123456789
proxy=dat-loki-fixture-loki-mcp-auth-1

mode=full
case "${1:-}" in
  --gateway-tests) mode=gateway ;;
  "") ;;
  *) echo "usage: $0 [--gateway-tests]" >&2; exit 2 ;;
esac

fail() { echo "FAIL $*"; exit 1; }

# 1. fixture. Seeding a populated Loki shifts the baseline, so seed only a fresh fixture.
fresh=0
docker ps --format '{{.Names}}' | grep -qx "$proxy" || fresh=1
scripts/loki-fixture.sh up
[ "$fresh" = 1 ] && scripts/loki-fixture.sh seed
# The bulk window sits 2 h before seeding and the spike 1 h; they age out of the tests' windows
# after ~3 h. To refresh: scripts/loki-fixture.sh down && scripts/loki-fixture.sh up && scripts/loki-fixture.sh seed

if [ "$mode" = gateway ]; then
  # The proxy is not published; its container IP on dat-mcp-out is reachable from the host.
  ip=$(docker inspect -f '{{(index .NetworkSettings.Networks "dat-mcp-out").IPAddress}}' "$proxy")
  [ -n "$ip" ] || fail "no dat-mcp-out address for $proxy"
  url="http://$ip:8080/mcp"
  if curl -s -m 3 -o /dev/null "http://$ip:8080/"; then
    DAT_MCP_FIXTURE_URL=$url cargo test -q -p dat-mcp --test gateway loki_fixture || {
      echo "FAIL loki_fixture. Fixture data ages out of the test windows after ~1-3 h; re-seed with:" >&2
      echo "  scripts/loki-fixture.sh down && scripts/loki-fixture.sh up && scripts/loki-fixture.sh seed" >&2
      exit 1
    }
  else
    # Fallback when the host cannot reach the bridge: run inside a container on dat-mcp-out.
    docker run --rm --network dat-mcp-out -v "$root:/src:ro" -v dat-mcp-e2e-target:/target -e CARGO_TARGET_DIR=/target \
      -w /src -e DAT_MCP_FIXTURE_URL="http://loki-mcp-auth:8080/mcp" rust:1-bookworm \
      cargo test -q -p dat-mcp --test gateway loki_fixture || {
      echo "FAIL loki_fixture. Fixture data ages out after ~1-3 h; re-seed with:" >&2
      echo "  scripts/loki-fixture.sh down && scripts/loki-fixture.sh up && scripts/loki-fixture.sh seed" >&2
      exit 1
    }
  fi
  echo PASS
  exit 0
fi

# 2. gateway image
docker build -q -f images/mcp/Dockerfile -t dat/mcp .

# 3. token in .env
if ! grep -q '^MCP_LOKI_TOKEN=' .env 2>/dev/null; then
  echo "adding MCP_LOKI_TOKEN=$token to $root/.env"
  echo "MCP_LOKI_TOKEN=$token" >> .env
fi

# 4. run the role
out=$(mktemp)
trap 'rm -f "$out"' EXIT
before=$(ls -d data/jobs/log_checker-* 2>/dev/null | sort || true)
DAT_PROFILE=e2e cargo run -q -p dat -- run log_checker --input '{}' --model haiku | tee "$out"
job=$(comm -13 <(echo "$before") <(ls -d data/jobs/log_checker-* | sort) | tail -1)
[ -n "$job" ] || fail "no job dir found under data/jobs"
id=$(basename "$job")

# 5. assertions
python3 -I - "$out" "$job" "data/mcp/audit/$id.jsonl" <<'PY' || exit 1
import json, sys
out, job, audit = sys.argv[1:]
def fail(m): print("FAIL", m); sys.exit(1)
try: o = json.load(open(out))
except Exception as e: fail(f"output is not JSON: {e}")
if o.get("status") not in ("ok", "findings", "monitoring_gap"): fail(f"bad status {o.get('status')!r}")
if not isinstance(o.get("findings"), list): fail("findings is not an array")
try: inp = json.load(open(f"{job}/input.json"))
except Exception as e: fail(f"input.json: {e}")
if "mcp_prefetch" not in inp: fail("input.json has no mcp_prefetch")
grant = {"loki_query", "loki_label_names", "loki_label_values"}
try: lines = [json.loads(l) for l in open(audit) if l.strip()]
except FileNotFoundError: lines = []
for l in lines:
    if l.get("status") not in ("ok", "denied", "rejected"): fail(f"audit status {l.get('status')!r}: {l}")
    if l.get("status") == "ok" and l.get("tool") not in grant: fail(f"ok call outside grant: {l}")
print("info: checkout in findings:", "checkout" in json.dumps(o["findings"]))
print("PASS")
PY
