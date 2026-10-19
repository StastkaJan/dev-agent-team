#!/usr/bin/env bash
# Usage: scripts/credentials-test.sh <id>
# One haiku call in an agent container; prints the quota windows of that account.
set -euo pipefail
id=${1:?credential id}
root=$(cd "$(dirname "$0")/.." && pwd)
key=CLAUDE_TOKEN_$(echo "$id" | tr 'a-z-' 'A-Z_')
CLAUDE_CODE_OAUTH_TOKEN=$(grep "^$key=" "$root/.env" | cut -d= -f2-) || { echo "$key not in .env" >&2; exit 1; }
export CLAUDE_CODE_OAUTH_TOKEN
docker run --rm -e CLAUDE_CODE_OAUTH_TOKEN dat/agent-base \
    -p "Reply with just: ok" --model haiku --output-format stream-json --verbose --max-turns 1 \
  | python3 -I "$root/scripts/quota_summary.py"
