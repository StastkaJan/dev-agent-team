#!/usr/bin/env bash
# Usage: scripts/update.sh [--now]
# Source checkout: pull, rebuild dat and dat-app, rebuild the Docker images whose
# sources changed, then restart `dat serve` (after running jobs finish, unless --now),
# the phone server (`dat-remote`, when it runs as the service)
# and the app if it was running.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

old=$(git rev-parse HEAD)
if git rev-parse --abbrev-ref '@{u}' >/dev/null 2>&1; then
    git pull --ff-only
else
    echo "branch $(git branch --show-current) has no upstream, building it as is"
fi
new=$(git rev-parse HEAD)

cargo build --release --locked
scripts/install-bin.sh
# Units from before bin/ run target/release/dat, which the next build overwrites under them.
units=${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user
if grep -qs target/release/dat "$units/dat-serve.service"; then
    scripts/install-desktop.sh
fi
if grep -qs target/release/dat "$units/dat-remote.service"; then
    echo "dat-remote.service still runs target/release/dat: rm $units/dat-remote.service && bin/dat remote serve --systemd"
fi
(cd app && pnpm install --frozen-lockfile && pnpm tauri build --no-bundle)

changed() { [[ $old != "$new" ]] && ! git diff --quiet "$old" "$new" -- "$@"; }
missing() { ! docker image inspect "$1" >/dev/null 2>&1; }
if changed images/agent-base || missing dat/agent-base; then
    docker build -t dat/agent-base images/agent-base
fi
if changed images/agent-playwright || missing dat/agent-playwright; then
    docker build -t dat/agent-playwright images/agent-playwright
fi
if changed images/proxy crates/proxy Cargo.lock || missing dat/proxy; then
    docker build -f images/proxy/Dockerfile -t dat/proxy .
fi

if systemctl --user is-active --quiet dat-serve 2>/dev/null; then
    # A restart interrupts running jobs: agent containers carry the dat.job label.
    while [[ ${1:-} != --now ]] && [[ -n $(docker ps -q --filter label=dat.job) ]]; do
        echo "waiting for $(docker ps -q --filter label=dat.job | wc -l) running job(s) (--now to skip)"
        sleep 30
    done
    systemctl --user restart dat-serve
    echo "restarted dat-serve"
else
    echo "dat-serve service not running; start dat serve yourself (or scripts/install-desktop.sh)"
fi

# Phone access: terminals (tmux) outlive the restart (KillMode=process); phones reconnect.
if systemctl --user is-active --quiet dat-remote 2>/dev/null; then
    systemctl --user restart dat-remote
    echo "restarted dat-remote"
elif pgrep -f "(^|/)dat remote serve( |$)" >/dev/null; then
    echo "dat remote serve runs outside the service: restart it yourself (or: bin/dat remote serve --systemd)"
fi

if pkill -x dat-app; then
    sleep 1
    setsid -f "$root/target/release/dat-app" >/dev/null 2>&1
    echo "restarted dat-app"
fi
echo "updated to $(git log --oneline -1)"
