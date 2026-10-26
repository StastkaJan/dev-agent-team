#!/usr/bin/env bash
# Two-box aym acceptance test (docs/superpowers/specs/2026-10-26-stack-boxes-design.md §8).
# Needs: Sysbox, dat/box, aym's ssp-* images on this host, an aym checkout (AYM_SRC),
# and data/worktrees on a nosuid,nodev mount. Uses profile e2e with a temporary local
# repos.yaml (backed up and restored). Usage: scripts/box-acceptance.sh
# Network: `proxy`, the default mode, on purpose. The only in-box build here (ssp-rabbit)
# pulls from Docker Hub, which is on every box allowlist, and the test needs nothing else
# (vendor/ is copied in). aym's real recipe uses `network: open` for pecl, composer's git
# fallback and its GitLab npm registry; set NETWORK=open to run this script that way
# (needs `docker build -t dat/egress images/egress`).
NETWORK=${NETWORK:-proxy}
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
AYM_SRC=${AYM_SRC:-$HOME/Projects/r2b2/aym}
export DAT_PROFILE=e2e
DAT="$ROOT/target/release/dat"
WT="$ROOT/data/worktrees"
LOCAL="$ROOT/config/local/e2e"
fail() { echo "FAIL: $*" >&2; exit 1; }
step() { echo; echo "== $*"; }
box_id() { docker exec "dat-box-$1" docker image inspect -f '{{.Id}}' ssp-rabbit:latest; }
vol() { docker inspect -f '{{index .Config.Labels "dat.boxcache"}}' "dat-box-$1"; }

cargo build -q --release -p dat
[ -d "$AYM_SRC/.git" ] || fail "AYM_SRC=$AYM_SRC is not a checkout"
mkdir -p "$WT" "$LOCAL"
findmnt -n -o OPTIONS -T "$WT" | grep -q nosuid || fail "$WT is not nosuid,nodev; run dat doctor"

BAK="$LOCAL/repos.yaml.acceptance-bak"
[ -e "$BAK" ] && fail "$BAK exists from an earlier run; restore it (mv $BAK $LOCAL/repos.yaml) and retry"
LOGS=$(mktemp -d)
MOVED=0 WROTE=0
restore() {
  for k in ACC-A ACC-B ACC-C; do "$DAT" stack down "$k" >/dev/null 2>&1 || true; done
  [ "$WROTE" = 1 ] && rm -f "$LOCAL/repos.yaml"
  [ "$MOVED" = 1 ] && mv "$BAK" "$LOCAL/repos.yaml"
  for k in ACC-A ACC-B ACC-C; do git -C "$AYM_SRC" worktree remove --force "$WT/$k" 2>/dev/null || true; done
  git -C "$AYM_SRC" branch -D acc-dockerfile >/dev/null 2>&1 || true
  echo "logs: $LOGS"
}
trap restore EXIT
if [ -f "$LOCAL/repos.yaml" ]; then mv "$LOCAL/repos.yaml" "$BAK"; MOVED=1; fi
WROTE=1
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
    network: $NETWORK
    preload_images:
      - ssp-app
      - ssp-assets
      - {image: ssp-rabbit, context: _docker/rabbit}
    files: [.env.local, "backend/src/**/config.local.neon", _docker/app/injector.sh, _docker/assets/injector.sh]
    prepare: |
      mkdir -p .worktrees.d && chown $(id -u):$(id -g) .worktrees.d
      docker network inspect intranet >/dev/null 2>&1 || docker network create --subnet 172.21.0.0/16 intranet
  commands:
    test: php -d xdebug.mode=off vendor/bin/codecept run unit && php -d xdebug.mode=off vendor/bin/codecept run functional tests/functional/mailing/MailingDumpCest.php
EOF

step "worktrees: A and C on master, B with a changed _docker/rabbit/Dockerfile"
BASE=$(git -C "$AYM_SRC" rev-parse master)
git -C "$AYM_SRC" worktree add -q -f --detach "$WT/ACC-A" "$BASE"
git -C "$AYM_SRC" worktree add -q -f --detach "$WT/ACC-C" "$BASE"
git -C "$AYM_SRC" worktree add -q -f -b acc-dockerfile "$WT/ACC-B" "$BASE"
echo 'LABEL dat.acceptance="b"' >> "$WT/ACC-B/_docker/rabbit/Dockerfile"
git -C "$WT/ACC-B" -c user.name=acc -c user.email=acc@example.invalid commit -qam "acceptance: change app Dockerfile"
for k in ACC-A ACC-B ACC-C; do rsync -a "$AYM_SRC/backend/vendor" "$WT/$k/backend/"; done
HOST_ID=$(docker image inspect -f '{{.Id}}' ssp-rabbit:latest)
HOST_IDS_BEFORE=$(docker images --no-trunc -q | sort | md5sum)

step "1+2: two boxes at once; A preloads, B builds"
"$DAT" stack gate aym test --worktree "$WT/ACC-A" --base "$BASE" > $LOGS/acc-A.log 2>&1 & PA=$!
"$DAT" stack gate aym test --worktree "$WT/ACC-B" --base "$BASE" > $LOGS/acc-B.log 2>&1 & PB=$!
wait $PA || { tail -40 $LOGS/acc-A.log; fail "A failed"; }
wait $PB || { tail -40 $LOGS/acc-B.log; fail "B failed"; }
grep -E -q '"id":"[^"]*","image":"ssp-rabbit","source":"host"' $LOGS/acc-A.log || fail "A did not preload ssp-rabbit from the host"
grep -E -q '"context":"_docker/rabbit","image":"ssp-rabbit","source":"build"' $LOGS/acc-B.log || fail "B did not build ssp-rabbit in its box"
[ "$(box_id ACC-A)" = "$HOST_ID" ] || fail "A's ssp-rabbit differs from the host's"
[ "$(box_id ACC-B)" != "$HOST_ID" ] || fail "B uses the host's ssp-rabbit despite its Dockerfile change"
[ "$(docker images --no-trunc -q | sort | md5sum)" = "$HOST_IDS_BEFORE" ] || fail "host image store changed"
VOL_A=$(vol ACC-A); VOL_B=$(vol ACC-B); B_ID=$(box_id ACC-B)
[ "$VOL_A" != "$VOL_B" ] || fail "A and B share $VOL_A"

step "4: a third box waits while A and B are up"
timeout 40 "$DAT" stack gate aym test --worktree "$WT/ACC-C" --base "$BASE" > $LOGS/acc-C.log 2>&1 || true
grep -q box_waiting $LOGS/acc-C.log || fail "third box did not wait"

step "3: reuse after recreation"
"$DAT" stack down ACC-A; "$DAT" stack down ACC-B
# Admission leases the lowest free volume: recreate the box that held the lower one first,
# so each gets its own volume back.
if [[ "$VOL_A" < "$VOL_B" ]]; then ORDER="A B"; else ORDER="B A"; fi
for x in $ORDER; do
  "$DAT" stack gate aym test --worktree "$WT/ACC-$x" --base "$BASE" > "$LOGS/acc-${x}2.log" 2>&1 || { tail -40 "$LOGS/acc-${x}2.log"; fail "$x rerun failed"; }
done
[ "$(vol ACC-A)" = "$VOL_A" ] || fail "A got $(vol ACC-A), not its volume $VOL_A"
[ "$(vol ACC-B)" = "$VOL_B" ] || fail "B got $(vol ACC-B), not its volume $VOL_B"
grep -E -q '"copied":false,"id":"[^"]*","image":"ssp-rabbit"' "$LOGS/acc-A2.log" || fail "A copied ssp-rabbit again"
[ "$(box_id ACC-B)" = "$B_ID" ] || fail "B's in-box ssp-rabbit build was not a cache hit on $VOL_B"
grep -h '"phases"' "$LOGS/acc-A.log" "$LOGS/acc-A2.log" "$LOGS/acc-B.log" "$LOGS/acc-B2.log"

step "5: hygiene, a master run on B's volume drops B's built ssp-rabbit"
"$DAT" stack down ACC-B                 # A keeps its volume, so C must lease B's
"$DAT" stack gate aym test --worktree "$WT/ACC-C" --base "$BASE" > $LOGS/acc-C2.log 2>&1 || fail "C failed"
[ "$(vol ACC-C)" = "$VOL_B" ] || fail "C did not lease B's volume"
[ "$(docker exec dat-box-ACC-C docker images -q ssp-rabbit | wc -l)" = 1 ] || fail "stale ssp-rabbit versions left in $VOL_B"
[ "$(box_id ACC-C)" = "$HOST_ID" ] || fail "C runs B's ssp-rabbit"

step "6: host safety after teardown"
"$DAT" stack down ACC-A; "$DAT" stack down ACC-C
for k in ACC-A ACC-B ACC-C; do
  bad=$(find "$WT/$k" \( ! -user "$(id -u)" -o -perm /6000 \) -print -quit)
  [ -z "$bad" ] || fail "$k has $bad (wrong owner or setuid)"
done
[ -z "$(docker ps -a --filter label=dat.box --format '{{.Names}}' | grep '^dat-box-ACC-')" ] || fail "ACC boxes left"
[ -z "$(docker network ls --format '{{.Name}}' | grep '^dat-box-ACC-')" ] || fail "ACC box networks left"
[ -z "$(docker ps -a --format '{{.Names}}' | grep '^dat-egress-ACC-')" ] || fail "ACC egress containers left"
echo; echo "ACCEPTANCE PASSED"
