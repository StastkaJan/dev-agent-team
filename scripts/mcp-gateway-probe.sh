#!/usr/bin/env bash
# R14 probe: real Claude CLI <-> real dat/mcp gateway <-> Loki fixture (needs scripts/loki-fixture.sh up+seed).
# Env: DAT_PROXY_ALLOW_DIR must be the RUNNING dat-proxy's allow dir (e.g. the live checkout's data/proxy/allow; default data/proxy/allow), DAT_ENV_FILE (default .env; reads CLAUDE_TOKEN_CLAUDE_CEPI)
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
allow_dir=${DAT_PROXY_ALLOW_DIR:-$root/data/proxy/allow}
env_file=${DAT_ENV_FILE:-$root/.env}
[ -d "$allow_dir" ] || { echo "DAT_PROXY_ALLOW_DIR $allow_dir does not exist; point it at the running dat-proxy's allow dir" >&2; exit 1; }
gw=dat-mcp-probe
tmp=$(mktemp -d)
key=probe-$(head -c8 /dev/urandom | od -An -tx1 | tr -d ' \n')
cleanup() { rm -f "$allow_dir/$key"; docker rm -f "$gw" "$gw-agent" >/dev/null 2>&1 || true; rm -rf "$tmp"; }
trap cleanup EXIT
CLAUDE_CODE_OAUTH_TOKEN=$(grep '^CLAUDE_TOKEN_CLAUDE_CEPI=' "$env_file" | cut -d= -f2- | tr -d "\"'")
export CLAUDE_CODE_OAUTH_TOKEN

mkdir -m 700 "$tmp"/{etc,grants,oauth,audit}
cat > "$tmp/etc/gateway.json" <<'J'
{"servers":{"loki":{"url":"http://loki-mcp-auth:8080/mcp","auth":{"bearer":"MCP_LOKI_TOKEN"},
 "tools":{"loki_query":{"read_only":true,"deny_args":["url","token","password"],
  "limits":{"args":{"limit":{"max":500,"default":100}}}}}}}}
J
echo '{"MCP_LOKI_TOKEN":"fixture-loki-token-0123456789"}' > "$tmp/etc/secrets.json"
head -c16 /dev/urandom | od -An -tx1 | tr -d ' \n' > "$tmp/etc/host.token"
echo "{\"job\":\"probe\",\"role\":\"probe\",\"tools\":{\"loki\":[\"loki_query\"]},\"max_calls\":5,\"expires\":$(( $(date +%s) + 600 ))}" > "$tmp/grants/$key.json"

docker rm -f "$gw" >/dev/null 2>&1 || true
docker run -d --name "$gw" --user "$(id -u):$(id -g)" --read-only --cap-drop ALL --security-opt no-new-privileges --memory 512m --cpus 1 --network dat-mcp-out \
  -v "$tmp/etc:/etc/dat-mcp:ro" -v "$tmp/grants:/grants:ro" -v "$tmp/oauth:/oauth:rw" -v "$tmp/audit:/audit:rw" dat/mcp >/dev/null
docker network connect --alias dat-mcp dat-agents "$gw"
sleep 2

echo api.anthropic.com > "$allow_dir/$key"
export DAT_MCP_KEY=$key
cfg='{"mcpServers":{"loki":{"type":"http","url":"http://dat-mcp:8080/loki","headers":{"Authorization":"Bearer ${DAT_MCP_KEY}"}}}}'
docker run --rm --init --name "$gw-agent" --security-opt no-new-privileges --user "$(id -u):$(id -g)" -e HOME=/tmp --read-only --tmpfs /tmp:exec,size=1g \
  --cap-drop ALL --network dat-agents -e CLAUDE_CODE_OAUTH_TOKEN -e DAT_MCP_KEY \
  -e HTTPS_PROXY=http://$key:x@dat-proxy:3128 -e HTTP_PROXY=http://$key:x@dat-proxy:3128 \
  -e NO_PROXY=dat-mcp -e no_proxy=dat-mcp -e CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 \
  dat/agent-base -p 'Use the loki_query tool to count error lines for app checkout in the last hour (query: {app="checkout"} |= "error"), then reply with the number.' \
  --model haiku --output-format stream-json --verbose --max-turns 4 --tools "" --permission-mode bypassPermissions \
  --no-session-persistence --setting-sources user --mcp-config "$cfg" --strict-mcp-config \
  | grep -E '"subtype":"init"|"type":"result"|mcp__' | cut -c1-${PROBE_CUT:-700} || true
echo "--- audit"; cat "$tmp"/audit/* 2>&1 | cut -c1-400 || true
echo "--- gateway log"; docker logs "$gw" 2>&1 | tail -20 | cut -c1-300 || true
