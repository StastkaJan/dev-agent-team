#!/usr/bin/env bash
# Usage: scripts/setup-stack.sh <repo> [block.yaml] [checkout]
# Sets this machine up to run a docker compose repository in boxes (MANUAL.md §7). With
# block.yaml (a repo block, e.g. docs/stacks/aym.yaml; $SOURCE, $UID and $GID are filled in),
# merges it into config/local/<active profile>/repos.yaml as <repo>, with `source` set to
# checkout when given. Then builds the box images and the preload images that have a `context`,
# checks the `files:` exist in the checkout and the worktrees mount, and runs `dat doctor`.
# Safe to re-run. Prints the sudo commands it can't run itself.
set -euo pipefail
repo=${1:?repo name}
block=${2:-}
src=${3:+$(realpath "$3")}
root=$(cd "$(dirname "$0")/.." && pwd)
profile=$(cat "$root/config/active_profile" 2>/dev/null || echo default)
dat=$(ls -t "$root"/target/{release,debug}/dat 2>/dev/null | head -1 || true)
[[ -n $dat ]] || { echo "no dat binary: cargo build --release -p dat" >&2; exit 1; }
mkdir -p "$root/config/local/$profile"

# Merge, don't overwrite: other repos stay, and so do this repo's keys the block doesn't set.
# Prints the repo's `files:` and its checkout for the check below. PyYAML drops comments.
files=$(python3 -I - "$root/config/local/$profile/repos.yaml" "$repo" "$block" "$src" "$(id -u)" "$(id -g)" <<'EOF'
import sys, os, string, yaml
path, repo, block, src, uid, gid = sys.argv[1:]
repos = (yaml.safe_load(open(path)) if os.path.exists(path) else None) or {}
entry = repos.setdefault(repo, {})
if src:
    entry["source"] = src
if block:
    text = string.Template(open(block).read()).safe_substitute(SOURCE=entry.get("source", ""), UID=uid, GID=gid)
    entry.update(yaml.safe_load(text))
    yaml.safe_dump(repos, open(path, "w"), sort_keys=False)
    print(f"wrote {repo} to {path}", file=sys.stderr)
if "stack" not in entry:
    sys.exit(f"{repo} has no `stack:` in {path}: pass a block.yaml")
print(entry.get("source", ""))
print(*(f["path"] if isinstance(f, dict) else f for f in entry["stack"].get("files", [])), sep="\n")
EOF
)

checkout=$(head -1 <<<"$files")
missing=0
if [[ -n $checkout ]]; then
  shopt -s globstar
  while IFS= read -r f; do
    [[ -z $f ]] || compgen -G "$checkout/$f" >/dev/null || { echo "missing $checkout/$f" >&2; missing=1; }
  done < <(tail -n +2 <<<"$files")
elif [[ -n $(tail -n +2 <<<"$files") ]]; then
  echo "\`files:\` need a source checkout: pass it as the third argument" >&2; missing=1
fi
((missing == 0)) || exit 1

docker build -q -t dat/box "$root/images/box" >/dev/null
docker build -q -t dat/egress "$root/images/egress" >/dev/null
# Preload images with a `context` get their dat.context label here; the others are the project's
# own images (doctor reports any that are missing).
"$dat" stack images "$repo" | grep '^docker build' | bash >/dev/null 2>&1
echo "built dat/box, dat/egress and the $repo context images"

wt=$root/data/worktrees
mkdir -p "$wt"
opts=$(findmnt -no OPTIONS --target "$wt")
if [[ ,$opts, != *,nosuid,* || ,$opts, != *,nodev,* ]]; then
  echo
  echo "run once (sudo):"
  echo "  sudo mount --bind -o nosuid,nodev $wt $wt"
  grep -qs " $wt " /etc/fstab \
    || echo "  echo '$wt $wt none bind,nosuid,nodev,nofail 0 0' | sudo tee -a /etc/fstab"
  echo
fi

"$dat" doctor
