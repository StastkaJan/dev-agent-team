#!/usr/bin/env bash
# Usage: scripts/install-bin.sh
# Copies dat, dat-proxy and dat-mcp from target/release to bin/, the copy the services run.
# Each lands under a temp name and is renamed into place: a running dat keeps its old
# file, while cargo rewriting target/release in place kills it (SIGBUS).
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
mkdir -p "$root/bin"
for b in dat dat-proxy dat-mcp; do
    src=$root/target/release/$b
    [[ -x $src ]] || { echo "target/release/$b missing: cargo build --release" >&2; exit 1; }
    install -m 755 "$src" "$root/bin/.$b.tmp"
    mv -f "$root/bin/.$b.tmp" "$root/bin/$b"
done
echo "installed dat, dat-proxy, dat-mcp to $root/bin"
