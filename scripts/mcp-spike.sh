#!/usr/bin/env bash
# Phase 0 probes (spec §11). Usage: CLAUDE_CODE_OAUTH_TOKEN=... scripts/mcp-spike.sh <mode> [extra claude args...]
# Env: DAT_PROXY_ALLOW_DIR (default data/proxy/allow), SPIKE_HDR_VAR (default DAT_MCP_KEY), SPIKE_NO_STUB=1
set -euo pipefail
mode=${1:?mode}; shift
root=$(cd "$(dirname "$0")/.." && pwd)
allow_dir=${DAT_PROXY_ALLOW_DIR:-$root/data/proxy/allow}
hdr_var=${SPIKE_HDR_VAR:-DAT_MCP_KEY}
docker rm -f dat-mcp-stub >/dev/null 2>&1 || true
if [ -z "${SPIKE_NO_STUB:-}" ]; then
  docker run -d --name dat-mcp-stub --network dat-agents --network-alias dat-mcp -e MODE="$mode" \
    -v "$root/tests/fixtures/mcp-stub/stub.py:/stub.py:ro" python:3.13-slim python /stub.py >/dev/null
fi
key=spike-$(head -c8 /dev/urandom | od -An -tx1 | tr -d ' \n')
trap 'rm -f "$allow_dir/$key"; docker rm -f dat-mcp-stub >/dev/null 2>&1 || true' EXIT
echo api.anthropic.com > "$allow_dir/$key"
cfg='{"mcpServers":{"stub":{"type":"http","url":"http://dat-mcp:8080/stub","headers":{"Authorization":"Bearer ${'$hdr_var'}"}}}}'
export "$hdr_var=k-$key"
docker run --rm --init --user "$(id -u):$(id -g)" -e HOME=/tmp --read-only --tmpfs /tmp:exec,size=1g \
  --cap-drop ALL --network dat-agents -e CLAUDE_CODE_OAUTH_TOKEN -e "$hdr_var" \
  -e HTTPS_PROXY=http://$key:x@dat-proxy:3128 -e HTTP_PROXY=http://$key:x@dat-proxy:3128 \
  -e NO_PROXY=dat-mcp -e no_proxy=dat-mcp -e CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 \
  dat/agent-base -p "Call the echo tool with text hello, then reply done." --model haiku \
  --output-format stream-json --verbose --max-turns 3 --tools "" --permission-mode bypassPermissions \
  --no-session-persistence --setting-sources user --mcp-config "$cfg" --strict-mcp-config "$@" \
  | grep -E "${SPIKE_FILTER:-\"subtype\":\"init\"|\"type\":\"result\"|mcp__}" | cut -c1-${SPIKE_CUT:-600} || true
echo "--- stub log"
docker logs dat-mcp-stub 2>&1 | grep REQ | cut -c1-900 || true
