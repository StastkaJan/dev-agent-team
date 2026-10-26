#!/usr/bin/env bash
# Two-box aym acceptance test (docs/superpowers/specs/2026-10-26-stack-boxes-design.md §8).
# Needs: Sysbox, dat/box, aym's ssp-* images on this host, an aym checkout (AYM_SRC),
# and data/worktrees on a nosuid,nodev mount. Uses profile e2e with a temporary local
# repos.yaml (backed up and restored). Usage: scripts/box-acceptance.sh
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
AYM_SRC=${AYM_SRC:-$HOME/Projects/r2b2/aym}
export DAT_PROFILE=e2e
DAT="$ROOT/target/release/dat"
WT="$ROOT/data/worktrees"
LOCAL="$ROOT/config/local/e2e"
fail() { echo "FAIL: $*" >&2; exit 1; }
step() { echo; echo "== $*"; }
box_id() { docker exec "dat-box-$1" docker image inspect -f '{{.Id}}' ssp-app:latest; }

cargo build -q --release -p dat
[ -d "$AYM_SRC/.git" ] || fail "AYM_SRC=$AYM_SRC is not a checkout"
mkdir -p "$WT" "$LOCAL"
findmnt -n -o OPTIONS -T "$WT" | grep -q nosuid || fail "$WT is not nosuid,nodev; run dat doctor"

[ -f "$LOCAL/repos.yaml" ] && mv "$LOCAL/repos.yaml" "$LOCAL/repos.yaml.acceptance-bak"
restore() {
  for k in ACC-A ACC-B ACC-C; do "$DAT" stack down "$k" >/dev/null 2>&1 || true; done
  rm -f "$LOCAL/repos.yaml"
  [ -f "$LOCAL/repos.yaml.acceptance-bak" ] && mv "$LOCAL/repos.yaml.acceptance-bak" "$LOCAL/repos.yaml"
  for k in ACC-A ACC-B ACC-C; do git -C "$AYM_SRC" worktree remove --force "$WT/$k" 2>/dev/null || true; done
  git -C "$AYM_SRC" branch -D acc-dockerfile >/dev/null 2>&1 || true
}
trap restore EXIT
cat > "$LOCAL/repos.yaml" <<EOF
aym:
  vcs: local
  source: $AYM_SRC
  base: master
  stack:
    compose: docker-compose.yml
    service: app
    workdir: /var/docker/backend
    user: "$(id -u)"
    memory: 6g
    cpus: 4
    preload_images:
      - ssp-rabbit
      - ssp-assets
      - {image: ssp-app, context: _docker/app, build_args: {DOCKER_UID: "$(id -u)"}}
    files: [.env, .env.local, "backend/src/**/config.local.neon"]
    prepare: |
      mkdir -p .worktrees.d && chown $(id -u):$(id -g) .worktrees.d
      docker network inspect intranet >/dev/null 2>&1 || docker network create --subnet 172.21.0.0/16 intranet
  commands:
    test: php -d xdebug.mode=off vendor/bin/codecept run unit && php -d xdebug.mode=off vendor/bin/codecept run functional tests/functional/mailing/MailingDumpCest.php
EOF

step "worktrees: A and C on master, B with a changed _docker/app/Dockerfile"
BASE=$(git -C "$AYM_SRC" rev-parse master)
git -C "$AYM_SRC" worktree add -q -f --detach "$WT/ACC-A" "$BASE"
git -C "$AYM_SRC" worktree add -q -f --detach "$WT/ACC-C" "$BASE"
git -C "$AYM_SRC" worktree add -q -f -b acc-dockerfile "$WT/ACC-B" "$BASE"
echo 'LABEL dat.acceptance="b"' >> "$WT/ACC-B/_docker/app/Dockerfile"
git -C "$WT/ACC-B" -c user.name=acc -c user.email=acc@example.invalid commit -qam "acceptance: change app Dockerfile"
for k in ACC-A ACC-B ACC-C; do rsync -a "$AYM_SRC/backend/vendor" "$WT/$k/backend/"; done
HOST_ID=$(docker image inspect -f '{{.Id}}' ssp-app:latest)
HOST_IDS_BEFORE=$(docker images --no-trunc -q | sort | md5sum)

step "1+2: two boxes at once; A preloads, B builds"
"$DAT" stack gate aym test --worktree "$WT/ACC-A" --base "$BASE" > /tmp/acc-A.log 2>&1 & PA=$!
"$DAT" stack gate aym test --worktree "$WT/ACC-B" --base "$BASE" > /tmp/acc-B.log 2>&1 & PB=$!
wait $PA || { tail -40 /tmp/acc-A.log; fail "A failed"; }
wait $PB || { tail -40 /tmp/acc-B.log; fail "B failed"; }
grep -E -q '"id":"[^"]*","image":"ssp-app","source":"host"' /tmp/acc-A.log || fail "A did not preload ssp-app from the host"
grep -E -q '"context":"_docker/app","image":"ssp-app","source":"build"' /tmp/acc-B.log || fail "B did not build ssp-app in its box"
[ "$(box_id ACC-A)" = "$HOST_ID" ] || fail "A's ssp-app differs from the host's"
[ "$(box_id ACC-B)" != "$HOST_ID" ] || fail "B uses the host's ssp-app despite its Dockerfile change"
[ "$(docker images --no-trunc -q | sort | md5sum)" = "$HOST_IDS_BEFORE" ] || fail "host image store changed"

step "4: a third box waits while A and B are up"
timeout 40 "$DAT" stack gate aym test --worktree "$WT/ACC-C" --base "$BASE" > /tmp/acc-C.log 2>&1 || true
grep -q box_waiting /tmp/acc-C.log || fail "third box did not wait"

step "3: reuse after recreation"
"$DAT" stack down ACC-A; "$DAT" stack down ACC-B
"$DAT" stack gate aym test --worktree "$WT/ACC-A" --base "$BASE" > /tmp/acc-A2.log 2>&1 || fail "A rerun failed"
grep -q '"copied":false' /tmp/acc-A2.log || fail "A copied ssp-app again"
"$DAT" stack gate aym test --worktree "$WT/ACC-B" --base "$BASE" > /tmp/acc-B2.log 2>&1 || fail "B rerun failed"
grep -h '"phases"' /tmp/acc-A.log /tmp/acc-A2.log /tmp/acc-B.log /tmp/acc-B2.log

step "5: hygiene, a master run on B's volume drops B's built ssp-app"
VOL_B=$(docker inspect -f '{{index .Config.Labels "dat.boxcache"}}' dat-box-ACC-B)
"$DAT" stack down ACC-B                 # A keeps its volume, so C must lease B's
"$DAT" stack gate aym test --worktree "$WT/ACC-C" --base "$BASE" > /tmp/acc-C2.log 2>&1 || fail "C failed"
[ "$(docker inspect -f '{{index .Config.Labels "dat.boxcache"}}' dat-box-ACC-C)" = "$VOL_B" ] || fail "C did not lease B's volume"
[ "$(docker exec dat-box-ACC-C docker images -q ssp-app | wc -l)" = 1 ] || fail "stale ssp-app versions left in $VOL_B"
[ "$(box_id ACC-C)" = "$HOST_ID" ] || fail "C runs B's ssp-app"

step "6: host safety after teardown"
"$DAT" stack down ACC-A; "$DAT" stack down ACC-C
for k in ACC-A ACC-B ACC-C; do
  bad=$(find "$WT/$k" \( ! -user "$(id -u)" -o -perm /6000 \) -print -quit)
  [ -z "$bad" ] || fail "$k has $bad (wrong owner or setuid)"
done
[ -z "$(docker ps -aq --filter label=dat.box)" ] || fail "boxes left"
echo; echo "ACCEPTANCE PASSED"
