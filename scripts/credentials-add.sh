#!/usr/bin/env bash
# Usage: scripts/credentials-add.sh [--claude|--codex] <id>
# Log in with the account for <id> (private browser window for a 2nd account).
# The token is taken from the setup-token output automatically; no copy-paste.
# --codex: a ChatGPT-plan login for Codex models instead, made just for dat (it must not
# share a login with your own codex: each refreshes, and a twice-used refresh token logs out).
set -euo pipefail
codex=
case ${1:-} in --codex) codex=1; shift ;; --claude) shift ;; esac
id=${1:?credential id, e.g. sub-a}
root=$(cd "$(dirname "$0")/.." && pwd)
umask 077
key=$([[ -n $codex ]] && echo CODEX || echo CLAUDE)_TOKEN_$(echo "$id" | tr 'a-z-' 'A-Z_')
save() {
    local env=$root/.env
    touch "$env" && chmod 600 "$env"
    { grep -v "^$key=" "$env" || true; printf '%s=%s\n' "$key" "$1"; } > "$env.tmp" && mv "$env.tmp" "$env"
    echo "saved $key in .env (${#1} chars)"
    # A login the provider refused stays unused until a check of the new token succeeds.
    local dat=$root/bin/dat
    [[ -x $dat ]] || dat=$root/target/release/dat
    [[ ! -x $dat ]] || "$dat" --root "$root" creds --refresh ||
        echo "couldn't check it: run \`dat creds --refresh\` once dat is set up" >&2
}

if [[ -n $codex ]]; then
    home=$(mktemp -d "$root/.codex-login.XXXXXX")
    trap 'rm -rf "$home"' EXIT
    # Device code: a browser login's localhost callback can't reach into the container.
    docker run -it --rm --user "$(id -u):$(id -g)" -e HOME=/tmp -e CODEX_HOME=/codex -v "$home:/codex" \
        --entrypoint codex dat/agent-base login --device-auth -c cli_auth_credentials_store=file || true
    token=$(python3 -I - "$home/auth.json" <<'PY'
import base64, json, sys
a = json.load(open(sys.argv[1]))
assert a.get("auth_mode") == "chatgpt" and a["tokens"]["refresh_token"], "not a ChatGPT login"
print("codex-chatgpt:" + base64.urlsafe_b64encode(json.dumps(a, separators=(",", ":")).encode()).decode().rstrip("="))
PY
) || { echo "no ChatGPT login in $home/auth.json, nothing saved" >&2; exit 1; }
    save "$token"
    exit
fi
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
save "$token"
