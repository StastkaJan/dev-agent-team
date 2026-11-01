#!/usr/bin/env bash
# Compile check of the Android app (no APK, no linker): cargo check and clippy for
# aarch64-linux-android, and that none of the desktop-only crates or features reach the
# Android build.
set -euo pipefail

cd "$(dirname "$0")/.."

. scripts/android-env.sh

target=aarch64-linux-android
# Desktop only: the host side (dat-api, dat-core, rusqlite, PTYs, dat-remote's server) and the tray.
desktop_only='rusqlite|dat-api|dat-core|portable-pty|autostart|tray-icon|dat-remote feature "server"'

cargo check -p dat-app --target "$target"
cargo clippy -p dat-app --target "$target" -- -D warnings

# Captured first, so a failing cargo tree fails the script instead of grepping nothing.
tree=$(cargo tree -p dat-app --target "$target" -e normal,features)
leaked=$(grep -E "$desktop_only" <<<"$tree" || true)
if [ -n "$leaked" ]; then
  echo "android-check: desktop-only crates or features in the Android build:" >&2
  echo "$leaked" >&2
  exit 1
fi
echo "android-check: ok"
