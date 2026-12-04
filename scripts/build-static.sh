#!/usr/bin/env bash
# Usage: scripts/build-static.sh
# Builds dat-mcp and dat-proxy as static (musl) binaries in a rust:1-alpine container, for the
# images `dat worker setup` builds on a worker from this laptop's binaries (dat/mcp, dat/proxy,
# whose runtime is Debian bookworm): a binary linked on a newer host glibc doesn't start there.
# Same arch as this host (no cross-compiling). Results: target/static/dat-mcp, target/static/dat-proxy;
# setup takes them when they're newer than the binaries beside dat.
# The build and cargo caches stay in target/alpine and target/alpine-cargo, so rebuilds are quick.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
command -v docker >/dev/null || { echo "docker is needed to build the static binaries" >&2; exit 1; }
mkdir -p "$root/target/alpine" "$root/target/alpine-cargo" "$root/target/static"
# A linked target (e.g. to a build-cache disk) dangles in the container: mount its real
# directory where the link points.
link=()
if [[ -L $root/target ]]; then
    to=$(readlink "$root/target")
    [[ $to == /* ]] || to=/src/$to
    link=(-v "$(readlink -f "$root/target")":"$to")
fi
docker run --rm -u "$(id -u):$(id -g)" -e CARGO_HOME=/src/target/alpine-cargo \
    -v "$root":/src "${link[@]}" -w /src rust:1-alpine \
    sh -c 'cargo build --release --locked -p dat-mcp -p dat-proxy --target-dir target/alpine'
for b in dat-mcp dat-proxy; do
    src=$root/target/alpine/release/$b
    [[ -x $src ]] || { echo "target/alpine/release/$b missing after the build" >&2; exit 1; }
    # A temp name, then a rename: a running copy keeps its old file.
    install -m 755 "$src" "$root/target/static/.$b.tmp"
    mv -f "$root/target/static/.$b.tmp" "$root/target/static/$b"
done
echo "built static dat-mcp, dat-proxy in $root/target/static"
