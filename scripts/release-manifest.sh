#!/usr/bin/env bash
# Prints dat-release.json for a worker release (spec §9.1). Reads data only: it never runs
# anything from the artifact.
# Usage: release-manifest.sh <version> <tarball> <policy.json> <release-info.json> > dat-release.json
set -euo pipefail

[[ $# -eq 4 ]] || { echo "usage: $0 <version> <tarball> <policy.json> <release-info.json>" >&2; exit 2; }
version=$1 tarball=$2 policy=$3 info=$4

built=$(jq -er '.release // empty' "$info") \
  || { echo "$info reports no release: the build had no parsable DAT_RELEASE" >&2; exit 1; }
[[ $built == "$version" ]] || { echo "the build is release $built, not $version" >&2; exit 1; }

sha=$(sha256sum "$tarball" | cut -d' ' -f1)
size=$(stat -c %s "$tarball")

jq -n \
  --arg version "$version" \
  --arg name "$(basename "$tarball")" \
  --arg sha "$sha" \
  --argjson size "$size" \
  --arg released_at "$(date -u +%FT%TZ)" \
  --slurpfile policy "$policy" \
  --slurpfile info "$info" '
  $policy[0] as $p | $info[0] as $i | {
    version: $version,
    proto: $i.proto,
    proto_min: $i.proto_min,
    auto: (($p.not_auto // {}) | has($version) | not),
    rollback_to_previous: (($p.no_rollback // {}) | has($version) | not),
    min_updater: $p.min_updater,
    released_at: $released_at,
    assets: [{name: $name, target: "linux-x86_64", size: $size, sha256: $sha}]
  }'
