#!/usr/bin/env bash
# Keep a cargo target dir from growing without bound.
# Usage: target-sweep.sh [TARGET_DIR...]   (default: ./target)
# Debug profile only (release has no incremental and holds the running
# dat-app binary): keep the 2 newest incremental dirs per crate (e.g. bin + test
# build of `dat`), drop the rest; if the dir is still over CAP_GB, remove it all
# (next build is a full rebuild). Skips a profile while cargo holds its lock.
# Env: CAP_GB (default 40), KEEP (default 2).
set -euo pipefail
CAP_GB=${CAP_GB:-40}
KEEP=${KEEP:-2}

sweep() { # $1 = profile dir, e.g. target/debug; runs under cargo's own lock
  local p=$1
  if [ -d "$p/incremental" ]; then
    # newest first; strip the -<hash> suffix to get the crate name
    ls -dt "$p"/incremental/*/ 2>/dev/null | while read -r d; do
      d=${d%/}; n=${d##*/}; echo "${n%-*} $d"
    done | awk -v k="$KEEP" '++seen[$1] > k {print $2}' | xargs -r rm -rf
  fi
  local gb=$(( $(du -sk "$p" | cut -f1) / 1048576 ))
  if [ "$gb" -gt "$CAP_GB" ]; then
    echo "$p: ${gb}G > ${CAP_GB}G, removing"
    find "$p" -mindepth 1 -maxdepth 1 ! -name .cargo-lock -exec rm -rf {} +
  fi
}
export -f sweep; export CAP_GB KEEP

for t in "${@:-target}"; do
  for p in "$t"/debug; do
    [ -f "$p/.cargo-lock" ] || continue
    before=$(du -sh "$p" | cut -f1)
    if flock -n "$p/.cargo-lock" bash -c 'sweep "$0"' "$p"; then
      echo "$p: $before -> $(du -sh "$p" | cut -f1)"
    else
      echo "$p: cargo busy, skipped"
    fi
  done
done
