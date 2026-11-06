#!/usr/bin/env bash
# Run after AYM's host dependency install; manifests and lockfiles stay unchanged.
# Usage: bash scripts/aym-ui-overlay.sh UI_CHECKOUT AYM_CHECKOUT
set -euo pipefail

ui=$(realpath "${1:?UI checkout required}")
fe=$(realpath "${2:?AYM checkout required}/frontend_v2")
test -f "$fe/package.json"
test -d "$fe/node_modules"

# Build before replacing anything: a failed build leaves installed packages intact.
(cd "$ui" && yarn build)
packs=$(mktemp -d)
trap 'rm -rf "$packs"' EXIT
for pkg in styles react; do
    (cd "$ui/packages/$pkg" && npm pack --ignore-scripts --silent --pack-destination "$packs" >/dev/null)
done
for pkg in styles react; do
    name=$(node -p 'require(process.argv[1]).name' "$ui/packages/$pkg/package.json")
    case "$name" in
        @r2b2/ui|@r2b2/ui-react) ;;
        *) echo "Unexpected UI package: $name" >&2; exit 1 ;;
    esac
    archive=$(node -p 'const p=require(process.argv[1]); p.name.replace(/^@/, "").replace("/", "-") + "-" + p.version + ".tgz"' "$ui/packages/$pkg/package.json")
    dest="$fe/node_modules/$name"
    test ! -L "$dest"
    mkdir -p "$dest"
    # Yarn can nest dependencies here; replace only the package's own files.
    find "$dest" -mindepth 1 -maxdepth 1 ! -name node_modules -exec rm -rf {} +
    tar -xzf "$packs/$archive" -C "$dest" --strip-components=1
    echo "Overlaid $name from $ui"
done
node - "$fe" <<'JS'
const fs = require('fs'), path = require('path'), root = process.argv[2]
const pkg = require(root + '/node_modules/@r2b2/ui-react/package.json')
const app = require(root + '/package.json')
const have = { ...app.dependencies, ...app.devDependencies }
const installed = name => [root + '/node_modules', root + '/node_modules/@r2b2/ui-react/node_modules']
    .some(dir => fs.existsSync(path.join(dir, name, 'package.json')))
const missing = [
    ...Object.keys(pkg.dependencies || {}).filter(name => !installed(name)),
    ...Object.keys(pkg.peerDependencies || {}).filter(name => !name.startsWith('@r2b2/') && !(name in have)),
]
if (missing.length) throw new Error('Local UI needs dependencies: ' + missing.join(', '))
JS
rm -rf "$fe/.cache/webpack" "$fe/node_modules/.cache" "$fe/.cache/ts.tsbuildinfo"
mkdir -p "$fe/.ui-packs"
printf '%s %s %s\n' "$(git -C "$ui" rev-parse HEAD)" "$(git -C "$ui" branch --show-current)" "$ui" > "$fe/.ui-packs/REF"
echo "Local dependency override recorded in $fe/.ui-packs/REF; CI still uses the pinned registry packages."
