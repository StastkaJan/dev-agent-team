#!/usr/bin/env bash
# Usage: scripts/install-desktop.sh [--uninstall]
# Linux: app menu entry for dat-app and a systemd user service for `dat serve`.
# The service runs a copy of dat in bin/ (scripts/install-bin.sh), so a rebuild can't
# overwrite the binary under the running service (SIGBUS).
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
desktop=${XDG_DATA_HOME:-$HOME/.local/share}/applications/dat-app.desktop
unit_dir=${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user
unit=$unit_dir/dat-serve.service

if [[ ${1:-} == --uninstall ]]; then
    systemctl --user disable --now dat-serve 2>/dev/null || true
    rm -f "$desktop" "$unit"
    systemctl --user daemon-reload
    echo "removed $desktop and $unit"
    exit 0
fi

for bin in dat dat-app; do
    [[ -x $root/target/release/$bin ]] || { echo "target/release/$bin missing, build first (README, Setup step 5)" >&2; exit 1; }
done

"$root/scripts/install-bin.sh"
mkdir -p "$(dirname "$desktop")" "$unit_dir"
cat > "$desktop" <<EOF
[Desktop Entry]
Type=Application
Name=dev-agent-team
Comment=Inbox, issues and reviews of the dev agent team
Exec=/bin/bash -lc "exec '$root/target/release/dat-app'"
Icon=$root/app/src-tauri/icons/128x128.png
Terminal=false
Categories=Development;
EOF

# Both start through a login shell so they get the PATH from your profile at each
# start (~/.local/bin, /snap/bin, ...): dat calls docker, git, acli, bkt, gh and glab.
# A PATH set only in ~/.bashrc on Ubuntu, or only in zsh/fish config, is not seen.
cat > "$unit" <<EOF
[Unit]
Description=dev-agent-team orchestrator (dat serve)
After=network-online.target

[Service]
WorkingDirectory=$root
Environment=DAT_ROOT=$root
ExecStart=/bin/bash -lc "exec '$root/bin/dat' serve"
Restart=on-failure
RestartSec=10

[Install]
WantedBy=default.target
EOF

systemctl --user daemon-reload
systemctl --user enable --now dat-serve
echo "installed $desktop"
echo "installed $unit (logs: journalctl --user -u dat-serve -f)"
