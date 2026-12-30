#!/usr/bin/env bash
# Usage: scripts/setup-stack.sh <repo> [block.yaml] [checkout]
# Sets this machine up to run a docker compose repository in boxes (MANUAL.md §7). With
# block.yaml (a repo block, e.g. docs/stacks/example.yaml; $SOURCE, $UID and $GID are filled in),
# merges it into config/local/<active profile>/repos.yaml as <repo>, with `source` set to
# checkout when given. Then checks the `files:` (patterns: in the checkout; `{path, from}`: the
# `from` file, a regular file with mode 0600 or 0400), builds the box images and the preload
# images that have a `context`, checks the worktrees mount, and runs `dat doctor`.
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
# Prints the repo's checkout, then its `files:` for the check below: `P<tab>pattern` or
# `F<tab>from file` (`~/` expanded as dat does). PyYAML drops comments.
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
    # Multi-line strings (`prepare`) stay readable `|` blocks, not one escaped line.
    class Dumper(yaml.SafeDumper): pass
    Dumper.add_representer(str, lambda d, s: d.represent_scalar("tag:yaml.org,2002:str", s, style="|" if "\n" in s else None))
    yaml.dump(repos, open(path, "w"), Dumper=Dumper, sort_keys=False)
    print(f"wrote {repo} to {path}", file=sys.stderr)
if "stack" not in entry:
    sys.exit(f"{repo} has no `stack:` in {path}: pass a block.yaml")
print(entry.get("source", ""))
def src_of(f):
    if not isinstance(f, dict):
        return f"P\t{f}"
    fr = str(f.get("from", ""))
    home = os.environ.get("HOME", "")
    fr = os.path.join(home, fr[2:]) if fr.startswith("~/") else home if fr == "~" else fr
    return f"F\t{fr}"
print(*(src_of(f) for f in entry["stack"].get("files", [])), sep="\n")
EOF
)

checkout=$(head -1 <<<"$files")
missing=0
shopt -s globstar
while IFS=$'\t' read -r kind f; do
  if [[ $kind == F ]]; then
    # dat's own check (check_from_file): an absolute path to a regular file only its owner reads.
    if [[ $f != /* || ! -f $f ]]; then
      echo "missing \`from\` file $f (an absolute path, or ~/…)" >&2; missing=1
    elif (( (8#$(stat -L -c %a "$f") & 8#177) != 0 )); then
      echo "\`from\` file $f must have mode 0600 or 0400: chmod 600 $f" >&2; missing=1
    fi
  elif [[ -z $checkout ]]; then
    echo "\`files:\` pattern $f needs a source checkout: pass it as the third argument" >&2; missing=1
  else
    compgen -G "$checkout/$f" >/dev/null || { echo "missing $checkout/$f" >&2; missing=1; }
  fi
done < <(tail -n +2 <<<"$files" | grep .)
((missing == 0)) || exit 1

docker build -q -t dat/box "$root/images/box" >/dev/null
docker build -q -t dat/egress "$root/images/egress" >/dev/null
# Preload images with a `context` get their dat.context label here; the others are the project's
# own images (doctor reports any that are missing).
"$dat" stack images "$repo" | { grep '^docker build' || true; } | bash >/dev/null 2>&1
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
