#!/usr/bin/env bash
# Usage: scripts/credentials-test.sh <id>
# One haiku call in an agent container; prints the quota windows of that account.
set -euo pipefail
id=${1:?credential id}
root=$(cd "$(dirname "$0")/.." && pwd)
docker run --rm --env-file "$root/secrets/$id.env" dat/agent-base \
    -p "Reply with just: ok" --model haiku --output-format stream-json --verbose --max-turns 1 \
  | python3 -I "$root/scripts/quota_summary.py"
