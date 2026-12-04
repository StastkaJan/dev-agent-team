#!/usr/bin/env bash
set -euo pipefail
script=$(realpath "$(dirname "$0")/aym-ui-overlay.sh")
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/bin" "$tmp/ui/packages/"{styles,react} "$tmp/aym/frontend_v2/node_modules/@r2b2/ui-react/node_modules/nested"
fe="$tmp/aym/frontend_v2"
printf '#!/bin/sh\nexit "${BUILD_EXIT:-0}"\n' > "$tmp/bin/yarn"
chmod +x "$tmp/bin/yarn"
export PATH="$tmp/bin:$PATH"
echo '{"name":"aym"}' > "$fe/package.json"
echo unchanged > "$fe/yarn.lock"
echo '{"name":"@r2b2/ui","version":"11.0.0"}' > "$tmp/ui/packages/styles/package.json"
echo '{"name":"@r2b2/ui-react","version":"11.0.0","dependencies":{"nested":"*"}}' > "$tmp/ui/packages/react/package.json"
echo '{"name":"nested"}' > "$fe/node_modules/@r2b2/ui-react/node_modules/nested/package.json"
echo old > "$fe/node_modules/@r2b2/ui-react/stale"
echo new > "$tmp/ui/packages/react/build.js"
git -C "$tmp/ui" init -q
git -C "$tmp/ui" add .
git -C "$tmp/ui" -c user.name=test -c user.email=test@example.invalid commit -qm fixture
mkdir -p "$fe/.cache/webpack" "$fe/node_modules/.cache"
echo stale > "$fe/.cache/ts.tsbuildinfo"
bash "$script" "$tmp/ui" "$tmp/aym"
test "$(cat "$fe/node_modules/@r2b2/ui-react/build.js")" = new
test -f "$fe/node_modules/@r2b2/ui-react/node_modules/nested/package.json"
test ! -e "$fe/node_modules/@r2b2/ui-react/stale"
test ! -e "$fe/.cache/ts.tsbuildinfo"
test ! -e "$fe/.cache/webpack"
test ! -e "$fe/node_modules/.cache"
test "$(cat "$fe/yarn.lock")" = unchanged
test "$(cat "$fe/package.json")" = '{"name":"aym"}'
test "$(cut -d ' ' -f 1 "$fe/.ui-packs/REF")" = "$(git -C "$tmp/ui" rev-parse HEAD)"
if BUILD_EXIT=1 bash "$script" "$tmp/ui" "$tmp/aym"; then
    echo 'Failed build unexpectedly succeeded' >&2; exit 1
fi
test "$(cat "$fe/node_modules/@r2b2/ui-react/build.js")" = new
rm "$fe/node_modules/@r2b2/ui-react/node_modules/nested/package.json"
if bash "$script" "$tmp/ui" "$tmp/aym"; then
    echo 'Missing dependency unexpectedly accepted' >&2; exit 1
fi
echo 'UI overlay checks passed'
