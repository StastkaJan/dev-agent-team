#!/usr/bin/env bash
# Checks that the workers already deployed will trust a release's signature (spec §9.1,
# rotation): a worker verifies release N+1 with the keys compiled into the release it runs, so
# the key that signed <minisig> must be CURRENT or NEXT in <keys.rs> of the last published
# release. Reads data only: it never runs anything from the artifact.
# A <keys.rs> with no key (the placeholder) passes: nothing deployed verifies signatures yet.
# Usage: release-key-check.sh <previous release's keys.rs> <dat-release.json.minisig>
set -euo pipefail

[[ $# -eq 2 ]] || { echo "usage: $0 <previous release's keys.rs> <dat-release.json.minisig>" >&2; exit 2; }
keys_rs=$1 minisig=$2

# A minisign public key is base64("Ed" + 8-byte key id + 32-byte key); a signature line is
# base64("ED" + key id + 64-byte signature). Prints the key id in hex.
key_id() { base64 -d 2>/dev/null | od -An -tx1 -j2 -N8 2>/dev/null | tr -d ' \n'; }

signer=$(sed -n 2p "$minisig" | key_id || true)
[[ $signer =~ ^[0-9a-f]{16}$ ]] || { echo "$minisig has no minisign signature line" >&2; exit 1; }

# The base64 keys inside the CURRENT and NEXT items, however rustfmt wraps them.
mapfile -t keys < <(tr '\n' ' ' < "$keys_rs" | grep -oE 'pub const (CURRENT|NEXT)[^;]*;' | grep -oE 'RW[A-Za-z0-9+/]{54}' || true)
if [[ ${#keys[@]} -eq 0 ]]; then
  echo "the previous release trusts no release key: no deployed updater checks this signature yet"
  exit 0
fi
trusted=()
for k in "${keys[@]}"; do
  id=$(printf '%s' "$k" | key_id)
  if [[ $id == "$signer" ]]; then
    echo "signed by key $signer, which the previous release trusts"
    exit 0
  fi
  trusted+=("$id")
done
echo "signed by key $signer, but the previous release trusts only ${trusted[*]}: every deployed worker would refuse this release" >&2
echo "rotate as docs/MANUAL.md says: ship the new key in NEXT one release before signing with it" >&2
exit 1
