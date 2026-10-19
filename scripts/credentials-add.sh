#!/usr/bin/env bash
# Usage: scripts/credentials-add.sh <id>
# Log in with the account for <id> (private browser window for a 2nd account).
# The token is taken from the setup-token output automatically; no copy-paste.
set -euo pipefail
id=${1:?credential id, e.g. sub-a}
root=$(cd "$(dirname "$0")/.." && pwd)
umask 077
log=$(mktemp "$root/.setup-token.XXXXXX")
trap 'rm -f "$log"' EXIT

# Wide terminal so the token isn't wrapped in the recorded output.
script -qfec "docker run -it --rm --entrypoint sh dat/agent-base -c 'stty cols 1000 2>/dev/null; exec claude setup-token'" "$log"

token=$(python3 -I "$root/scripts/extract_token.py" "$log" || true)
if [[ -z $token ]]; then
    echo "Token not found in the output. Paste it manually, then Enter and Ctrl-D:"
    stty -echo; token=$(cat); stty echo
    token=$(printf '%s' "$token" | sed 's/\x1b\[20[01]~//g' | tr -d '[:space:]')
fi
if [[ ! $token =~ ^sk-ant-oat[0-9A-Za-z_-]{40,}$ ]]; then
    echo "not a setup-token token (got ${#token} chars starting '${token:0:10}'), nothing saved" >&2
    exit 1
fi
key=CLAUDE_TOKEN_$(echo "$id" | tr 'a-z-' 'A-Z_')
env=$root/.env
touch "$env" && chmod 600 "$env"
{ grep -v "^$key=" "$env" || true; printf '%s=%s\n' "$key" "$token"; } > "$env.tmp" && mv "$env.tmp" "$env"
echo "saved $key in .env (${#token} chars)"
