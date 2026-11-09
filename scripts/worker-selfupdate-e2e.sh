#!/usr/bin/env bash
# The worker self-update harness (relay spec §12 "Self-update (VM or container with systemd --user)";
# plan R2d Task 6, decisions 11 and 12). Opt-in: it runs only with DAT_SELFUPDATE_E2E=1.
#
# Everything runs in ONE disposable privileged container (podman by default; docker with
# DAT_E2E_ENGINE=docker) with systemd as PID 1, its own dockerd (on an anonymous volume) and a user
# `owner` with linger: the worker (root /home/owner/dat-worker, asset home
# /home/owner/.local/share/dat-worker, both systemd user units) and the laptop (root
# /home/owner/laptop, paired over the connector's direct listener 127.0.0.1:7790). No unit, image,
# Docker tag or ~/.local/share of this machine is touched. On the host it writes its own temp dir
# (DAT_E2E_TMPDIR, default /var/tmp: the cargo target dirs and tarballs, several GB), which the trap
# removes with the container (and its volume), and two shared caches it leaves in place: cargo's own
# ($CARGO_HOME, default ~/.cargo: the registry and git checkouts the host builds fetch; set CARGO_HOME
# to keep them elsewhere) and the engine's image store, which keeps the pinned Fedora image it pulls.
#
# Build (on the host, from this checkout's HEAD for the tree and its working tree for the binaries,
# with your cargo toolchain): a throwaway minisign key (made inside the test container), then the
# test releases 0.0.1-e2e.1 … .8, each built with DAT_RELEASE, DAT_UPDATE_TEST_KEY (that key) and
# DAT_E2E_HOOKS=1, and packaged as release.yml's Package step does (`git archive` + target/release/
# dat, dat-proxy and dat-mcp; no dat-app). Every tree carries .1's dat-proxy and dat-mcp, so only the edits below change
# image contexts:
#   .1  this checkout                      .5  .4 + `# e2e 5` (policy: not_auto)
#   .2  .1 + `# e2e 2` in images/box       .6  .5 + `# e2e 6` (rollback allowed; the fault's target)
#   .3  .2 + `LABEL dat.e2e=3` in agent-base (image-only)
#   .4  .3 + `# e2e 4` (policy: no_rollback)
#   .7  .6 + a `RUN … exit 3` in agent-base (a deterministic build failure at the 4th image)
#   .8  .6 + an `ADD http://127.0.0.1:8001/…` in images/box (the mirror iptables blocks)
# A protocol bump can't be made by a build flag, so the "protocol-changing" cases use a context
# change: the decision treats both as incompatible (spec §9.2). Also built: a dev build (no
# DAT_RELEASE: the "checkout install") and, for the `setup-v2` case, dat from the baseline commit
# af3c47e (protocol 2, no self-update). The manifests are made with scripts/release-manifest.sh,
# signed with minisign and checked with `dat worker release-verify` inside the container, and
# served by `python3 -m http.server 8000 --bind 127.0.0.1` (update.source http://127.0.0.1:8000).
#
# Each case resets the worker (units stopped and removed, homes and dat/* tags removed, `setup
# --local` of its start release, paired again), prints what it checked and `PASS <case>` or
# `FAIL <case>: <why>` with the logs. DAT_E2E_CASES="install happy …" runs only those (default all;
# `install` always runs first). Needs: podman (or docker), git, cargo, tar, network (dnf, Docker
# Hub). The first install builds dat's five images from scratch (node, npm, Playwright): expect
# well over an hour for all cases. The hooks never ship: release.yml refuses a build whose
# `release-info` says `"e2e_hooks": true`.
#
# Tunables: DAT_E2E_OP_SECS (a long op, default 180), DAT_E2E_BUILD_WAIT (s for an update's
# download and builds, default 1500), DAT_E2E_GIVE_UP_SECS (the shortened 6 h bound, default 120),
# DAT_E2E_IMAGE (the base image).
# The `ow '…'` and `ce bash -c '…'` strings run in the container's shell: their `$W`, `$E`, `$WDAT` expand there.
# shellcheck disable=SC2016
set -euo pipefail
if [ "${DAT_SELFUPDATE_E2E:-}" != 1 ]; then
  echo "skipped: set DAT_SELFUPDATE_E2E=1 to run the worker self-update harness (builds 8 test releases from this checkout, then runs the update cases in a disposable privileged podman container with systemd and its own dockerd; DAT_E2E_ENGINE=docker for docker; needs network; over an hour)"
  exit 0
fi
cd "$(dirname "$0")/.."
unset DAT_ROOT

ENGINE=${DAT_E2E_ENGINE:-podman}
IMAGE=${DAT_E2E_IMAGE:-registry.fedoraproject.org/fedora:43@sha256:2658987140d6799d00ee4a07b6b92a3ddf72f1a7960d79f3547002be2691b236}
BASELINE=af3c47e
LONG=${DAT_E2E_OP_SECS:-180}
BUILD_WAIT=${DAT_E2E_BUILD_WAIT:-1500}
GIVE_UP=${DAT_E2E_GIVE_UP_SECS:-120}
CASES=${DAT_E2E_CASES:-all}
V1=0.0.1-e2e.1 V2=0.0.1-e2e.2 V3=0.0.1-e2e.3 V4=0.0.1-e2e.4 V5=0.0.1-e2e.5 V6=0.0.1-e2e.6 V7=0.0.1-e2e.7 V8=0.0.1-e2e.8
RELS=("$V1" "$V2" "$V3" "$V4" "$V5" "$V6" "$V7" "$V8")
MIN_UPDATER=0.0.0
POLICY="{\"min_updater\": \"$MIN_UPDATER\", \"not_auto\": {\"$V5\": \"e2e: installed by hand\"}, \"no_rollback\": {\"$V4\": \"e2e: no way back\"}}"
IMAGES=(dat/box dat/egress dat/proxy dat/agent-base dat/agent-playwright)
# The apply unit's log lines (update/apply.rs `say`), in order: the kill points of `applying-kill`.
MARKERS=("startup fence" "wait idle before the retag" "retag the images as" "swap current to" "restart dat-worker.service"
         "restart dat-worker-connector.service" "wait up to" "commit: the health marker is there")
MIRROR_REJECT=(OUTPUT -o lo -p tcp --dport 8001 -j REJECT --reject-with tcp-reset)
MIRROR_DROP=(OUTPUT -o lo -p tcp --dport 8001 -j DROP)

die() { echo "FAIL: $*" >&2; exit 1; }
case $ENGINE in podman | docker) ;; *) die "DAT_E2E_ENGINE must be podman or docker, not $ENGINE" ;; esac
for t in "$ENGINE" git cargo tar; do command -v "$t" >/dev/null || die "$t is not on PATH"; done
[ -z "$(git status --porcelain --untracked-files=no)" ] \
  || echo "note: the working tree has changes; the binaries are built from it, the release trees from HEAD"

# Decision 11: a release below `min_updater` would be refused manual, so every release (each one's
# predecessor in some case) must be above it. Checked before anything is built.
core_above() { # <release> <min>: the release's x.y.z is above min's (each release has a pre-release part)
  local a b c x y z
  IFS=. read -r a b c <<<"${1%%-*}"
  IFS=. read -r x y z <<<"$2"
  ((a > x || (a == x && (b > y || (b == y && c > z)))))
}
for v in "${RELS[@]}"; do core_above "$v" "$MIN_UPDATER" || die "$v doesn't satisfy min_updater $MIN_UPDATER"; done

T=$(mktemp -d "${DAT_E2E_TMPDIR:-/var/tmp}/dat-selfupdate-e2e.XXXXXX")
C=dat-selfupdate-e2e-$$
STARTED=''
cleanup() {
  local rc=$?
  set +e
  [ -n "$STARTED" ] && "$ENGINE" rm -f -v "$C" >/dev/null 2>&1
  rm -rf "$T"
  echo "cleanup: container $C and $T removed"
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# --- container helpers -------------------------------------------------------------------------

ce() { "$ENGINE" exec "$C" "$@"; }                 # as root
ce_in() { "$ENGINE" exec -i "$C" "$@"; }           # as root, stdin passed
# As owner, with the user manager's bus; `$1` runs in bash after /home/owner/e2e/env.sh.
ow() { "$ENGINE" exec -u owner -w /home/owner "$C" bash -c "source /home/owner/e2e/env.sh && $1"; }
q() { printf '%q' "$1"; }

# --- 1. the container ----------------------------------------------------------------------------

boot='dnf -y -q --setopt=install_weak_deps=False install systemd dbus-broker moby-engine docker-buildx git python3 minisign jq \
  iptables-nft procps-ng findutils tar gzip shadow-utils util-linux >/var/tmp/dnf.log 2>&1 || { cat /var/tmp/dnf.log; exit 1; }
exec /usr/sbin/init'
if [ "$ENGINE" = podman ]; then
  run_flags=(--systemd=always)
else
  run_flags=(--cgroupns=private --tmpfs /run --tmpfs /run/lock --tmpfs /tmp)
fi
echo "starting container $C from $IMAGE"
STARTED=1 # from here on the trap removes it (rm -f of a container that never came up is harmless)
# Both of the inner Docker's stores on anonymous volumes: with the containerd image store (moby 29),
# image layers live under /var/lib/containerd, and an overlay mount on the container's own overlay
# root fails ("failed to mount ... overlay ... invalid argument").
"$ENGINE" run -d --name "$C" --hostname dat-e2e --privileged "${run_flags[@]}" -v /var/lib/docker -v /var/lib/containerd \
  "$IMAGE" bash -c "$boot" >/dev/null
for ((i = 0; ; i++)); do
  [ "$("$ENGINE" inspect -f '{{.State.Running}}' "$C" 2>/dev/null)" = true ] || { "$ENGINE" logs "$C" 2>&1 | tail -30; die "the container stopped while installing packages"; }
  ce test -d /run/systemd/system 2>/dev/null && break
  ((i < 900)) || die "systemd didn't start in the container within 15 min"
  sleep 1
done
ce systemctl is-system-running --wait >/dev/null 2>&1 || true
ce systemctl enable --now docker >/dev/null
ce docker buildx version >/dev/null || die "docker buildx is missing in the container (dat builds with --builder default)"
ce useradd -m owner
ce usermod -aG docker,systemd-journal owner
ce loginctl enable-linger owner
OUID=$(ce id -u owner)
for ((i = 0; ; i++)); do
  ce test -S "/run/user/$OUID/bus" && break
  ((i < 60)) || die "the user manager of owner didn't start (linger)"
  sleep 1
done
ce mkdir -p /home/owner/e2e /home/owner/src /home/owner/laptops /home/owner/v2 /srv/releases /srv/mirror /srv/incoming
echo "e2e mirror" | ce_in tee /srv/mirror/e2e-mirror.txt >/dev/null
for s in "http 8000 /srv/releases" "mirror 8001 /srv/mirror"; do
  read -r name port dir <<<"$s"
  printf '[Unit]\nDescription=dat e2e %s\n[Service]\nExecStart=/usr/bin/python3 -m http.server %s --bind 127.0.0.1 --directory %s\n' "$name" "$port" "$dir" \
    | ce_in tee "/etc/systemd/system/dat-e2e-$name.service" >/dev/null
done
ce systemctl daemon-reload
ce systemctl start dat-e2e-http dat-e2e-mirror

ce_in tee /home/owner/e2e/env.sh >/dev/null <<EOF
set -o pipefail
export HOME=/home/owner USER=owner XDG_RUNTIME_DIR=/run/user/$OUID DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$OUID/bus
W=/home/owner/dat-worker L=/home/owner/laptop E=/home/owner/e2e
WDAT=/home/owner/.local/share/dat-worker/current/dev-agent-team/target/release/dat
src() { echo "/home/owner/src/\$1/dev-agent-team"; }
lap() { local v=\$1; shift; "/home/owner/laptops/\$v/target/release/dat" --root "/home/owner/laptops/\$v" "\$@"; }
# A reader of update/state.json from outside the layout (Layout::from_env): works while current moves.
ustatus() { "\$(src $V1)/target/release/dat" --root "\$W" worker update status "\$@"; }
EOF
# q.py <expr>: evaluates <expr> over the JSON on stdin (as s); a non-string result printed as JSON.
ce_in tee /home/owner/e2e/q.py >/dev/null <<'EOF'
import json, sys
s = json.load(sys.stdin)
v = eval(sys.argv[1], {"s": s, "len": len, "any": any, "all": all, "sorted": sorted})
print(v if isinstance(v, str) else json.dumps(v))
EOF
# conn.py: `dat worker check --json`'s Connection row as `welcome: …` or `refused: …`.
ce_in tee /home/owner/e2e/conn.py >/dev/null <<'EOF'
import json, sys
text = sys.stdin.read()
rows = []
for line in text.splitlines():
    try:
        d = json.loads(line)
    except ValueError:
        continue
    if isinstance(d, dict) and "checks" in d:
        rows = [r for r in d["checks"] if r.get("name") == "Connection"]
if not rows:
    print("refused: " + " ".join(text.split()))
else:
    print(("welcome: " if rows[0].get("ok") else "refused: ") + rows[0].get("detail", ""))
EOF
# op.sh <laptop release> <op id> <secs>: `dat worker e2e-op` from that laptop, appended to op-<id>.out
# with an `exit <code>` line; again with the same id it follows the op (it isn't started twice).
ce_in tee /home/owner/e2e/op.sh >/dev/null <<'EOF'
#!/bin/bash
source /home/owner/e2e/env.sh
lap "$1" worker e2e-op w "$2" "$3" >> "$E/op-$2.out" 2>&1
echo "exit $?" >> "$E/op-$2.out"
EOF
# rpc.py <dat> <root> <op id> <secs> <proto>: an SSH-style client: `dat worker rpc`, hello, then
# `start e2e_sleep`; prints the hello answer and the `started` line. Never runs `rpc` while
# daemon.sock doesn't answer (rpc would start a daemon of its own outside systemd).
ce_in tee /home/owner/e2e/rpc.py >/dev/null <<'EOF'
import json, os, signal, socket, subprocess, sys
dat, root, op_id, secs, proto = sys.argv[1:6]
s = socket.socket(socket.AF_UNIX)
s.settimeout(5)
try:
    s.connect(os.path.join(root, "data/worker/daemon.sock"))
except OSError as e:
    print(json.dumps({"no_daemon": str(e)}))
    sys.exit(3)
s.close()
signal.alarm(30)
p = subprocess.Popen([dat, "--root", root, "worker", "rpc"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
def send(m):
    p.stdin.write(json.dumps(m) + "\n")
    p.stdin.flush()
send({"op": "hello", "version": int(proto), "client": "ssh-e2e"})
print(p.stdout.readline().strip())
send({"start": {"id": op_id, "op": "e2e_sleep", "args": {"secs": int(secs)}}})
for line in p.stdout:
    m = json.loads(line)
    if "started" in m and m["started"].get("id") == op_id:
        print(json.dumps(m))
        break
p.stdin.close()
p.terminate()
p.wait()
EOF
# pair.sh <worker dat> <0|1: replace the laptop's key for w>: `dat worker pair` on the worker,
# `dat worker add w --pair -` on the laptop root L, confirmed with `y`; then every per-release laptop
# root gets L's config/local and client.key (one laptop, several dat releases).
ce_in tee /home/owner/e2e/pair.sh >/dev/null <<'EOF'
#!/bin/bash
source /home/owner/e2e/env.sh
wd=$1
cd "$E" && rm -f answer pair.out add.out && mkfifo answer || exit 1
exec 3<>answer
"$wd" --root "$W" worker pair --json --direct 127.0.0.1:7790 <&3 > pair.out 2>&1 &
pp=$!
for _ in $(seq 60); do grep -q '"code"' pair.out && break; sleep 1; done
code=$(python3 -I -c '
import json, sys
for l in open(sys.argv[1]):
    try:
        print(json.loads(l)["code"]); break
    except (ValueError, KeyError, TypeError):
        pass' pair.out)
[ -n "$code" ] || { echo "no pairing code: $(cat pair.out)"; kill $pp; exit 1; }
extra=()
[ "$2" = 1 ] && extra=(--replace-key)
printf '%s\n' "$code" | "$L/target/release/dat" --root "$L" worker add w --pair - --json "${extra[@]}" > add.out 2>&1 &
ap=$!
for _ in $(seq 60); do grep -q '"pending"' pair.out && break; sleep 1; done
echo y >&3
wait $pp || { echo "dat worker pair failed: $(cat pair.out)"; exit 1; }
wait $ap || { echo "dat worker add --pair failed: $(cat add.out)"; exit 1; }
exec 3>&-
grep '"done"' add.out | grep -q '"ok":true' || { echo "dat worker add --pair: $(cat add.out)"; exit 1; }
for d in /home/owner/laptops/*/; do
  rm -rf "$d/config/local" && mkdir -p "$d/config" "$d/data/worker" \
    && cp -a "$L/config/local" "$d/config/" && cp -p "$L/data/worker/client.key" "$d/data/worker/client.key" || exit 1
done
EOF
ce chmod +x /home/owner/e2e/op.sh /home/owner/e2e/pair.sh

# --- 2. the key and the builds (host) --------------------------------------------------------------

ce bash -c 'mkdir -p /root/e2e && minisign -G -W -p /root/e2e/minisign.pub -s /root/e2e/minisign.key >/dev/null'
PUB=$(ce sed -n 2p /root/e2e/minisign.pub)
[ -n "$PUB" ] || die "no public key from minisign -G"
echo "throwaway release key $PUB"

# build <out dir> [<release>]: dat (hooks, test key; DAT_RELEASE only when given), dat-proxy and dat-mcp.
build() {
  local out=$1 rel=${2:-} e=(env -u DAT_RELEASE)
  [ -n "$rel" ] && e=(env "DAT_RELEASE=$rel")
  echo "building dat ${rel:-(dev build)}"
  "${e[@]}" DAT_UPDATE_TEST_KEY="$PUB" DAT_E2E_HOOKS=1 CARGO_TARGET_DIR="$T/target" \
    cargo build --release --locked -q -p dat -p dat-proxy -p dat-mcp
  mkdir -p "$out"
  cp "$T/target/release/dat" "$T/target/release/dat-proxy" "$T/target/release/dat-mcp" "$out/"
}
# edit <release> <tree>: the release's changes to this checkout's tree (header).
edit() {
  local box=$2/images/box/Dockerfile base=$2/images/agent-base/Dockerfile
  case $1 in
    "$V1") ;;
    "$V2") printf '# e2e 2\n' >> "$box" ;;
    "$V3") edit "$V2" "$2"; printf 'LABEL dat.e2e=3\n' >> "$base" ;;
    "$V4") edit "$V3" "$2"; printf '# e2e 4\n' >> "$box" ;;
    "$V5") edit "$V4" "$2"; printf '# e2e 5\n' >> "$box" ;;
    "$V6") edit "$V5" "$2"; printf '# e2e 6\n' >> "$box" ;;
    "$V7") edit "$V6" "$2"; printf 'RUN echo "e2e 7: a deterministic build failure" && exit 3\n' >> "$base" ;;
    "$V8") edit "$V6" "$2"; printf 'ADD http://127.0.0.1:8001/e2e-mirror.txt /e2e-mirror.txt\n' >> "$box" ;;
    *) die "no edit for $1" ;;
  esac
}
# package <release>: release.yml's Package step: the tracked tree, edited, plus the binaries.
package() {
  local v=$1 pkg=$T/pkg/$1
  rm -rf "$pkg" && mkdir -p "$pkg" "$T/out"
  git archive --prefix=dev-agent-team/ HEAD | tar -x -C "$pkg"
  edit "$v" "$pkg/dev-agent-team"
  printf '%s\n' "$POLICY" > "$pkg/dev-agent-team/release/policy.json"
  mkdir -p "$pkg/dev-agent-team/target/release"
  cp "$T/bin/$v/dat" "$pkg/dev-agent-team/target/release/dat"
  cp "$T/bin/$V1/dat-proxy" "$pkg/dev-agent-team/target/release/dat-proxy" # one dat-proxy: only `edit` changes contexts
  cp "$T/bin/$V1/dat-mcp" "$pkg/dev-agent-team/target/release/dat-mcp" # likewise one dat-mcp
  tar -czf "$T/out/dev-agent-team-v$v-linux-x86_64.tar.gz" -C "$pkg" dev-agent-team
}
for v in "${RELS[@]}"; do
  build "$T/bin/$v" "$v"
  package "$v"
done
build "$T/bin/dev"
selected() { [ "$CASES" = all ] || [[ " $CASES " == *" $1 "* ]]; }
if selected setup-v2; then
  echo "building dat at $BASELINE (protocol 2, no self-update)"
  mkdir -p "$T/v2src"
  git archive "$BASELINE" | tar -x -C "$T/v2src"
  (cd "$T/v2src" && CARGO_TARGET_DIR="$T/target-v2" cargo build --release --locked -q -p dat)
  "$ENGINE" cp "$T/target-v2/release/dat" "$C:/home/owner/v2/dat"
fi

# --- 3. sign and serve (container) -----------------------------------------------------------------

"$ENGINE" cp "$T/out/." "$C:/srv/incoming/"
"$ENGINE" cp "$T/bin/dev/dat" "$C:/srv/incoming/dat-dev"
for v in "${RELS[@]}"; do
  ce bash -euo pipefail -c '
    v=$1 tb=dev-agent-team-v$1-linux-x86_64.tar.gz d=/srv/releases/v$1 s=/home/owner/src/$1
    mkdir -p "$d" "$s" && cp "/srv/incoming/$tb" "$d/" && tar -xzf "$d/$tb" -C "$s"
    t=$s/dev-agent-team
    "$t/target/release/dat" worker release-info > "/srv/incoming/info-$v.json"
    jq -e --arg v "$v" ".release == \$v and .test_key == true and .e2e_hooks == true" "/srv/incoming/info-$v.json" >/dev/null \
      || { echo "release-info of $v: $(cat /srv/incoming/info-$v.json)"; exit 1; }
    "$t/scripts/release-manifest.sh" "$v" "$d/$tb" "$t/release/policy.json" "/srv/incoming/info-$v.json" > "$d/dat-release.json"
    minisign -S -s /root/e2e/minisign.key -m "$d/dat-release.json" >/dev/null
    "$t/target/release/dat" worker release-verify "$d/dat-release.json" "$d/dat-release.json.minisig" "$v" --tarball "$d/$tb"
    cp -al "$t" "/home/owner/laptops/$v"' _ "$v"
done
PROTO=$(ce jq -r .proto "/srv/incoming/info-$V1.json")
ce bash -euo pipefail -c "cp -al /home/owner/src/$V1/dev-agent-team /home/owner/laptop
  mkdir -p /home/owner/src/dev && cp -a /home/owner/src/$V1/dev-agent-team /home/owner/src/dev/
  rm -f /home/owner/src/dev/dev-agent-team/target/release/dat && cp /srv/incoming/dat-dev /home/owner/src/dev/dev-agent-team/target/release/dat
  chown -R owner:owner /home/owner"

# --- 4. helpers for the cases ----------------------------------------------------------------------

WHY=$T/why
fail() { echo "$*" > "$WHY"; exit 1; }
note() { echo "  checked: $*"; }
# Exists once the laptop L has paired: every later pairing replaces the key L pinned for w (a wipe gives the
# worker a new one). A file, not a variable: each case runs in a subshell of its own.
PAIRED=$T/paired

# worker_profile <true|false>: connector.listen and update: of the worker root.
worker_profile() {
  ow "mkdir -p \"\$W/config/local/worker\" && printf 'connector:\n  listen: [\"127.0.0.1:7790\"]\nupdate:\n  auto: %s\n  source: http://127.0.0.1:8000\n' $1 > \"\$W/config/local/worker/profile.yaml\""
}
# wipe: the worker gone (units, homes, dat/* tags, fault settings, mirror rules), the release server up.
wipe() {
  ow 'systemctl --user stop "e2e-op-*" e2e-setup dat-worker-update dat-worker-connector dat-worker 2>/dev/null
      systemctl --user reset-failed 2>/dev/null; systemctl --user unset-environment DAT_E2E_FAULT DAT_E2E_GIVE_UP_SECS
      rm -f ~/.config/systemd/user/dat-worker.service ~/.config/systemd/user/dat-worker-connector.service
      systemctl --user daemon-reload; rm -rf ~/.local/share/dat-worker "$W" "$E"/op-*.out "$E"/op-*.before "$E"/setup.out; true'
  ce bash -c 'docker images --format "{{.Repository}}:{{.Tag}}" | grep "^dat/" | xargs -r docker rmi -f >/dev/null 2>&1; true'
  mirror open
  ce systemctl start dat-e2e-http dat-e2e-mirror
}
# setup_local <tree> [args…]: `dat worker setup --local --json --yes` from that tree; its output.
setup_local() {
  local tree=$1
  shift
  ow "\"\$(src $tree)/target/release/dat\" --root \"\$W\" worker setup --local --systemd --json --yes $* 2>&1"
}
setup_ok() { grep '"done":true' <<<"$1" | grep -q '"ok":true'; }
pair() { # [worker dat] (the connector may still be starting: three tries)
  local wd=${1:-\$WDAT} out n replace=0
  [ -e "$PAIRED" ] && replace=1
  for n in 1 2 3; do
    if out=$(ow "\"\$E/pair.sh\" \"$wd\" $replace"); then
      touch "$PAIRED"
      return 0
    fi
    sleep 5
  done
  fail "pairing: $out"
}
# reset_worker <release>: a fresh worker installed from that release's tarball, paired with L.
reset_worker() {
  local out
  wipe
  worker_profile true
  out=$(setup_local "$1") || true
  setup_ok "$out" || fail "setup --local from $1: $(tail -8 <<<"$out")"
  pair
}
units_active() { ow 'systemctl --user is-active --quiet dat-worker dat-worker-connector'; }
# st <python expr over the state>: `dat worker update status --json`, evaluated.
st() { ow "ustatus --json | python3 -I \"\$E/q.py\" $(q "$1")"; }
wait_st() { # <expr> <secs> <what>
  local end=$((SECONDS + $2))
  until [ "$(st "$1" 2>/dev/null)" = true ]; do
    ((SECONDS < end)) || fail "timed out after $2 s waiting for $3; state: $(st s 2>&1)"
    sleep 2
  done
}
wait_commit() { # <release> [secs]
  wait_st "s.get('current') == '$1' and s.get('attempt') is None" "${2:-$BUILD_WAIT}" "the update to $1 to commit"
  units_active || fail "committed to $1, but the units aren't active"
}
# probe <laptop release>: one hello from that laptop (`dat worker check w --json`): welcome or refused.
probe() { ow "lap $1 worker check w --json 2>&1 | python3 -I \"\$E/conn.py\""; }
wait_probe() { # <laptop release> <text> <secs>: the probe once it contains <text>
  local end=$((SECONDS + $3)) out=''
  while :; do
    out=$(probe "$1" 2>&1) || true
    [[ $out == *"$2"* ]] && { echo "$out"; return 0; }
    ((SECONDS < end)) || fail "laptop $1 never saw '$2' within $3 s; last: $out"
    sleep 3
  done
}
# The laptop's ops: op_start runs `dat worker e2e-op` in a transient user unit; op_sync waits for it.
op_start() { ow "systemd-run --user --quiet --collect --unit=e2e-op-$2 \"\$E/op.sh\" $1 $2 $3"; }
op_sync() { ow "\"\$E/op.sh\" $1 $2 $3; cat \"\$E/op-$2.out\""; }
op_out() { ow "cat \"\$E/op-$1.out\" 2>/dev/null"; }
op_exit() { op_out "$1" | sed -n 's/^exit //p' | tail -1; }
op_status() { ow "cat \"\$W/data/worker/ops/$1/status\" 2>/dev/null"; }
wait_op_running() { # <id>
  local end=$((SECONDS + 90))
  until [ "$(op_status "$1")" = running ]; do
    ((SECONDS < end)) || fail "op $1 isn't running: $(op_out "$1")"
    sleep 1
  done
}
wait_op_done() { # <id> <secs>: the laptop's e2e-op exited 0 and the worker's op is done
  local end=$((SECONDS + $2))
  until [ -n "$(op_exit "$1")" ]; do
    ((SECONDS < end)) || fail "op $1 didn't end within $2 s: $(op_out "$1")"
    sleep 2
  done
  [ "$(op_exit "$1")" = 0 ] || fail "op $1 failed on the laptop: $(op_out "$1")"
  [ "$(op_status "$1")" = "done" ] || fail "op $1 is $(op_status "$1") on the worker, not done"
}
op_dir() { ow "test -e \"\$W/data/worker/ops/$1\""; }
# op_follow <laptop release> <id> <secs>: the laptop follows a known op again (its link went away).
op_follow() {
  ow "systemctl --user stop e2e-op-$2 2>/dev/null; systemctl --user reset-failed e2e-op-$2 2>/dev/null
      cat \"\$E/op-$2.out\" >> \"\$E/op-$2.before\" 2>/dev/null; rm -f \"\$E/op-$2.out\"; true"
  op_start "$@"
}
refused_start() { # <laptop release> <id>: a new e2e-op start from that laptop is refused `updating:`
  local out
  out=$(op_sync "$1" "$2" 5) || true
  [[ $out == *"updating:"* && $out != *'"event"'* ]] || fail "start $2 wasn't refused updating: $out"
  ! op_dir "$2" || fail "start $2 was refused but op dir $2 exists"
}
# ids [<tag>]: "<image> <id>" of the five images at that tag (default: the live tag).
ids() {
  local i
  for i in "${IMAGES[@]}"; do echo "$i $(ce docker image inspect -f '{{.Id}}' "$i${1:+:$1}" 2>/dev/null || echo missing)"; done
}
no_missing() { ! grep -q missing <<<"$1"; }
staging_tags() { ce docker images --format '{{.Repository}}:{{.Tag}}' | grep ':staging-' || true; }
tag_events_since() { # <unix time> <grep pattern>: image tag events since then naming the pattern
  ce docker events --since "$1" --until "$(ce date +%s)" --filter type=image --filter event=tag --format '{{.Actor.Attributes.name}}' \
    | grep -E -- "$2" || true
}
now_c() { ce date +%s; }
# The owner's user journal, read as the owner (as the product does): root's `journalctl --user-unit`
# matches _UID=0 and so never shows a user unit of owner's.
journal() { # <user unit> [<user unit>…] <since unix time>: their lines, interleaved by time
  local a=() since=${*: -1} u
  for u in "${@:1:$#-1}"; do a+=(-u "$(q "$u")"); done
  ow "journalctl --user -o cat --no-pager ${a[*]} --since @$since 2>/dev/null || true"
}
kill_apply_after() { # <marker> <since>: SIGKILL the apply unit once its log shows the marker
  local end=$((SECONDS + BUILD_WAIT))
  until journal dat-worker-update "$2" | grep -qF -- "$1"; do
    ((SECONDS < end)) || fail "the apply unit's log never showed '$1'"
    sleep 0.2
  done
  ow 'systemctl --user kill -s KILL dat-worker-update 2>/dev/null; true'
}
mirror() { # open | reject | drop: the iptables rule in front of the mirror on 127.0.0.1:8001
  ce bash -c "while iptables -D ${MIRROR_REJECT[*]} 2>/dev/null; do :; done; while iptables -D ${MIRROR_DROP[*]} 2>/dev/null; do :; done"
  case $1 in
    reject) ce iptables -I "${MIRROR_REJECT[@]}" ;;
    drop) ce iptables -I "${MIRROR_DROP[@]}" ;;
  esac
}
fault() { ow "systemctl --user set-environment DAT_E2E_FAULT=connector-exit@$1"; }
no_fault() { ow 'systemctl --user unset-environment DAT_E2E_FAULT'; }
rpc_start() { # <id> <secs>: the SSH-style start's `started` line, retried (60 s) while daemon.sock doesn't answer
  local out end=$((SECONDS + 60))
  until out=$(ow "python3 -I \"\$E/rpc.py\" \"\$WDAT\" \"\$W\" $1 $2 $PROTO" 2>&1) && [[ $out == *'"started"'* ]]; do
    ((SECONDS < end)) || fail "the SSH-style client got no started for $1: $out"
    sleep 1
  done
  echo "$out" | grep '"started"'
}
dump_logs() {
  echo "  --- update status"
  ow 'ustatus' 2>&1 | sed 's/^/  /' | tail -20
  local u
  for u in dat-worker-update dat-worker-connector dat-worker; do
    echo "  --- $u"
    ow "journalctl --user -o cat --no-pager -u $u -n 25" 2>&1 | sed 's/^/  /'
  done
}

# --- 5. the cases ----------------------------------------------------------------------------------

# Acceptance 1: `setup --local --systemd` of .1: both units, five live images equal to :dat-.1, linger.
case_install() {
  reset_worker "$V1"
  units_active || fail "dat-worker and dat-worker-connector aren't both active"
  [ "$(ce loginctl show-user owner -p Linger --value)" = yes ] || fail "linger is off"
  local live tagged
  live=$(ids) tagged=$(ids "dat-$V1")
  no_missing "$tagged" && [ "$live" = "$tagged" ] || fail "live images aren't :dat-$V1: $live / $tagged"
  [ "$(st "s.get('current')")" = "$V1" ] || fail "current isn't $V1"
  note "both units active, linger on, current $V1, five live images = :dat-$V1"
}

# Happy path: a laptop on .2 waits; all five built under staging-, retagged at the swap; health; use.
case_happy() {
  reset_worker "$V1"
  local t0 out staged=0 end
  t0=$(now_c)
  out=$(wait_probe "$V2" "updating dat to $V2" 60)
  note "laptop $V2: $out"
  end=$((SECONDS + BUILD_WAIT))
  until [ "$(st "s.get('current') == '$V2' and s.get('attempt') is None")" = true ]; do
    [ "$(st "len((s.get('attempt') or {}).get('staged') or []) == 5 and all(':staging-' in t for t in s['attempt']['staged'])")" = true ] && staged=1
    ((SECONDS < end)) || fail "no commit to $V2: $(st s)"
    sleep 1
  done
  units_active || fail "units not active after the commit"
  [ "$staged" = 1 ] || [ "$(tag_events_since "$t0" ':staging-' | wc -l)" -ge 5 ] || fail "never saw five :staging- builds"
  out=$(ids "dat-$V2")
  no_missing "$out" && [ "$(ids)" = "$out" ] || fail "live tags aren't :dat-$V2"
  [ -z "$(staging_tags)" ] || fail "staging tags left: $(staging_tags)"
  out=$(op_sync "$V2" happy-1 3)
  [ "$(op_exit happy-1)" = 0 ] && [ "$(op_status happy-1)" = "done" ] || fail "the laptop's op on $V2: $out"
  note "five :staging- builds, live = :dat-$V2, no staging tag left, units active, e2e-op from $V2 done"
}

# `draining`, first bullet (and acceptance 6): a needed update waits for the running op.
case_drain() {
  reset_worker "$V1"
  op_start "$V1" drain-1 "$LONG"
  wait_op_running drain-1
  local out
  out=$(wait_probe "$V2" "updating dat to $V2, waiting for 1 job" "$BUILD_WAIT")
  note "laptop $V2: $out"
  [ "$(st "s['attempt']['step'] == 'draining' and s['attempt']['mode'] == 'needed'")" = true ] || fail "not a needed drain: $(st s)"
  refused_start "$V1" drain-2
  wait_op_done drain-1 $((LONG + 120))
  wait_commit "$V2"
  note "a new start refused updating:, op drain-1 done, then committed to $V2"
}

# `draining`, second bullet: `--now` with a compatible laptop.
case_now() {
  reset_worker "$V1"
  op_start "$V1" now-1 "$LONG"
  wait_op_running now-1
  local out
  out=$(ow "\"\$WDAT\" --root \"\$W\" worker update --to $V2 --now 2>&1") || fail "dat worker update --now: $out"
  wait_st "(s.get('attempt') or {}).get('step') == 'draining'" "$BUILD_WAIT" "the drain"
  refused_start "$V1" now-2
  ow 'systemctl --user is-active --quiet e2e-op-now-1' || fail "the laptop's link to op now-1 dropped: $(op_out now-1)"
  wait_op_done now-1 $((LONG + 120))
  wait_commit "$V2"
  note "laptop $V1 stayed connected, its new start refused updating:, now-1 done (never failed), then $V2"
}

# `draining`, fourth bullet: an optional attempt on a busy worker.
case_optional() {
  reset_worker "$V1"
  op_start "$V1" opt-1 "$LONG"
  wait_op_running opt-1
  local out end
  out=$(ow "\"\$WDAT\" --root \"\$W\" worker update --to $V2 2>&1") || fail "dat worker update: $out"
  end=$((SECONDS + BUILD_WAIT))
  until ow 'ustatus' | grep -q "waiting for an idle moment"; do
    ((SECONDS < end)) || fail "update status never said 'waiting for an idle moment': $(ow ustatus)"
    sleep 2
  done
  out=$(op_sync "$V1" opt-2 5)
  [ "$(op_exit opt-2)" = 0 ] || fail "a start during the optional drain didn't run: $out"
  [ "$(st "s['attempt']['step'] == 'draining' and s['current'] == '$V1'")" = true ] || fail "applied while busy: $(st s)"
  wait_op_done opt-1 $((LONG + 120))
  wait_commit "$V2"
  note "'waiting for an idle moment', op opt-2 ran meanwhile, applied once opt-1 ended"
}

# A start from laptop $1 right after a restart: retried while the worker is away; it must end
# refused `updating`, never run.
first_admitted_refused() { # <laptop release> <id prefix>
  local n out
  for n in $(seq 1 40); do
    out=$(op_sync "$1" "$2-$n" 5) || true
    [[ $out == *'"event"'* || $out == *'"result"'* ]] && fail "start $2-$n ran after the restart: $out"
    [[ $out == *updating* ]] && { echo "$out" | grep -m1 updating; return 0; }
    sleep 1
  done
  fail "no answer to a start within 40 tries: $out"
}

# `draining`, fifth bullet: a connector restart, then a daemon restart, during a drain.
case_drain_restarts() {
  reset_worker "$V1"
  op_start "$V1" dr-1 "$LONG"
  wait_op_running dr-1
  wait_probe "$V2" "waiting for 1 job" "$BUILD_WAIT" >/dev/null
  ow 'systemctl --user restart dat-worker-connector'
  local out
  out=$(first_admitted_refused "$V1" dr-c)
  note "after the connector restart, the first start: $out"
  op_follow "$V1" dr-1 "$LONG" # follows the same op again (its link went with the connector)
  [ "$(op_status dr-1)" = running ] || fail "op dr-1 didn't survive the connector restart"
  ow 'systemctl --user restart dat-worker'
  out=$(first_admitted_refused "$V1" dr-d)
  note "after the daemon restart, the first start: $out; dr-1 is $(op_status dr-1) (a daemon restart ends its jobs)"
  wait_commit "$V2"
}

# Rollback and repair: a release without rollback whose connector exits at once.
case_repair() {
  reset_worker "$V1"
  fault "$V4"
  wait_probe "$V4" "updating dat to $V4" 60 >/dev/null
  wait_st "(s.get('repair') or {}).get('version') == '$V4' and s.get('attempt') is None" $((BUILD_WAIT + 400)) "repair on $V4"
  no_fault
  ow 'systemctl --user restart dat-worker-connector'
  local out
  out=$(wait_probe "$V4" "needs a manual repair after updating to $V4" 90)
  note "laptop $V4: $out"
  out=$(wait_probe "$V1" "needs a manual repair after updating to $V4" 30)
  note "laptop $V1 (any hello): $out"
  out=$(ow "\"\$WDAT\" --root \"\$W\" worker update --to $V4 2>&1") && fail "dat worker update wasn't refused: $out"
  [[ $out == *"needs a manual repair"* ]] || fail "dat worker update: $out"
  out=$(setup_local "$V1" --allow-downgrade) || true
  setup_ok "$out" || fail "setup --local from $V1: $(tail -8 <<<"$out")"
  [ "$(st "s.get('repair') is None and s.get('current') == '$V1'")" = true ] || fail "still in repair: $(st s)"
  note "repair on $V4, update_failed 'manual repair' to every hello, update refused, setup --local from $V1 cleared it"
}

# Rollback, first and second bullets: the same fault on a release that allows the rollback.
case_rollback() {
  reset_worker "$V1"
  local old out
  old=$(ids "dat-$V1")
  fault "$V6"
  wait_probe "$V6" "updating dat to $V6" 60 >/dev/null
  wait_st "'$V6' in s.get('failed', {}) and s.get('attempt') is None and s.get('current') == '$V1'" $((BUILD_WAIT + 400)) "the rollback"
  [ "$(ids)" = "$old" ] || fail "live tags aren't $V1's images again: $(ids) / $old"
  [ -z "$(staging_tags)" ] || fail "staging tags left: $(staging_tags)"
  out=$(wait_probe "$V6" "couldn't update to $V6" 60)
  note "laptop $V6: $out"
  sleep 60
  [ "$(st "s.get('attempt') is None")" = true ] || fail "the update was retried: $(st s)"
  units_active || fail "the rolled-back connector isn't running"
  out=$(op_sync "$V1" rb-1 3)
  [ "$(op_exit rb-1)" = 0 ] || fail "e2e-op on the rolled-back worker: $out"
  no_fault
  note "rolled back by retag (live ids = :dat-$V1's), failed[$V6], no retry, no attempt, $V1's connector serves the next op"
}

# Rollback, third bullet: an image-only update (.2 → .3) whose health fails late; an SSH client's start.
case_late_health() {
  reset_worker "$V2"
  fault "$V3"
  local t0 out end
  t0=$(now_c)
  wait_probe "$V3" "updating dat to $V3" 60 >/dev/null
  end=$((SECONDS + BUILD_WAIT))
  # Step 4 done: the daemon restarted on .3, and the apply waits (120 s) for a marker .3's connector never writes.
  until journal dat-worker-update "$t0" | grep -q "wait up to"; do
    [ "$(st "s.get('attempt') is None")" != true ] || fail "the attempt ended before its health wait: $(st s)"
    ((SECONDS < end)) || fail "the apply never reached its health wait"
    sleep 1
  done
  out=$(rpc_start ssh-late 5)
  [ "$(st "(s.get('attempt') or {}).get('step')")" = applying ] || fail "the start came after applying: $(st s)"
  [[ $out == *"error: updating:"* ]] || fail "the start during applying wasn't refused updating: $out"
  ! op_dir ssh-late || fail "op dir ssh-late exists after the refusal"
  note "during applying: $out"
  wait_st "'$V3' in s.get('failed', {}) and s.get('attempt') is None and s.get('current') == '$V2'" 600 "the rollback to $V2"
  no_fault
  out=$(rpc_start ssh-late 5)
  [[ $out == *'"status": "running"'* ]] || fail "the same start after the rollback: $out"
  end=$((SECONDS + 120))
  until [ "$(op_status ssh-late)" = "done" ]; do ((SECONDS < end)) || fail "ssh-late isn't done: $(op_status ssh-late)"; sleep 1; done
  out=$(rpc_start ssh-late 5)
  [[ $out == *'"status": "done"'* ]] || fail "the start sent again: $out"
  [ "$(ow "grep -c e2e_sleep \"\$W/data/worker/ops/ssh-late/events.jsonl\"")" = 1 ] || fail "ssh-late ran more than once"
  note "after the rollback the same start ran once (one e2e_sleep event; sent again it answers done)"
}

# `fetching` and `building`: a deterministic build failure (jobs keep running).
case_build_fail() {
  reset_worker "$V1"
  local before out
  before=$(ids)
  op_start "$V1" bf-1 60
  wait_op_running bf-1
  wait_probe "$V7" "updating dat to $V7" 60 >/dev/null
  wait_st "'$V7' in s.get('failed', {}) and s.get('attempt') is None" "$BUILD_WAIT" "the failed build of $V7"
  [ "$(ids)" = "$before" ] || fail "a live tag changed"
  [ -z "$(staging_tags)" ] || fail "staging tags left: $(staging_tags)"
  out=$(op_sync "$V1" bf-2 3)
  [ "$(op_exit bf-2)" = 0 ] || fail "a start after the failure: $out"
  wait_op_done bf-1 120
  note "failed[$V7]: $(st "s['failed']['$V7'].splitlines()[0]"); live tags unchanged, no staging tag, ops ran throughout"
}

# `fetching` and `building`: a transient build failure (mirror refused), then success.
case_build_transient() {
  reset_worker "$V1"
  mirror reject
  local out
  wait_probe "$V8" "updating dat to $V8" 60 >/dev/null
  wait_st "(s.get('attempt') or {}).get('last_error') is not None" "$BUILD_WAIT" "a retried build"
  out=$(wait_probe "$V8" "(retrying image build)" 60)
  note "laptop $V8: $out"
  out=$(op_sync "$V1" bt-1 3)
  [ "$(op_exit bt-1)" = 0 ] || fail "a start while the build retried: $out"
  mirror open
  wait_commit "$V8"
  [ "$(st "'$V8' not in s.get('failed', {})")" = true ] || fail "a failed mark for $V8"
  note "retried after 'connection refused', no drain meanwhile, then one update to $V8 without a mark"
}

# `fetching`: the source unreachable, retried, failed at the shortened bound.
case_unreachable() {
  reset_worker "$V1"
  ow "systemctl --user set-environment DAT_E2E_GIVE_UP_SECS=$GIVE_UP && systemctl --user restart dat-worker-connector"
  wait_probe "$V1" "welcome:" 60 >/dev/null
  ce systemctl stop dat-e2e-http
  local out
  wait_probe "$V2" "updating dat to $V2" 60 >/dev/null
  wait_st "(s.get('attempt') or {}).get('last_error') is not None" 300 "a retried download"
  out=$(wait_probe "$V2" "(retrying download)" 60)
  note "laptop $V2: $out"
  wait_st "'$V2' in s.get('failed', {}) and s.get('attempt') is None" $((GIVE_UP + 600)) "the attempt to give up"
  out=$(wait_probe "$V2" "couldn't update to $V2" 60)
  note "after ${GIVE_UP} s: $out"
  ce systemctl start dat-e2e-http
}

# `fetching`, last bullet: a release with `auto: false`.
case_not_auto() {
  reset_worker "$V1"
  local out
  out=$(wait_probe "$V5" "must install $V5 by hand" 300)
  [ "$(st "'$V5' in s.get('manual', {}) and s.get('attempt') is None")" = true ] || fail "no manual mark: $(st s)"
  note "laptop $V5: $out"
}

# `applying`: hellos between the retag and the connector restart (the apply unit paused with SIGSTOP once
# its log says it retags; a paused unit is still active, so the connector's watch doesn't relaunch it) get
# `updating`, never `images_missing`; then it goes on and commits.
case_applying_hello() {
  reset_worker "$V1"
  local t0 out v end
  t0=$(now_c)
  wait_probe "$V2" "updating dat to $V2" 60 >/dev/null
  end=$((SECONDS + BUILD_WAIT))
  until journal dat-worker-update "$t0" | grep -qF "retag the images as"; do
    ((SECONDS < end)) || fail "the apply unit never retagged"
    sleep 0.2
  done
  ow 'systemctl --user kill -s STOP dat-worker-update'
  note "paused after: $(journal dat-worker-update "$t0" | grep -F "apply " | tail -1)"
  for v in "$V2" "$V1"; do
    out=$(probe "$v")
    [[ $out == *"updating dat to $V2"* ]] || fail "laptop $v while the apply is paused: $out"
    [[ $out != *"images don't match"* ]] || fail "images_missing: $out"
    note "laptop $v: $out"
  done
  ow 'systemctl --user kill -s CONT dat-worker-update'
  wait_commit "$V2" 600
}

# After a kill of the apply unit, a hello while the attempt is still applying gets `updating`, never
# `images_missing` (the relaunched apply may have finished first: then nothing is checked).
hello_while_applying() {
  local out
  [ "$(st "(s.get('attempt') or {}).get('step')")" = applying ] || return 0
  out=$(probe "$V2")
  [[ $out != *"images don't match"* ]] || fail "images_missing during a re-run apply: $out"
  [[ $out == *"updating dat to $V2"* ]] || [ "$(st "(s.get('attempt') or {}).get('step')")" != applying ] \
    || fail "laptop $V2 during the re-run apply: $out"
  note "laptop $V2 after the kill: $out"
}

ended_consistently() { # after an apply was killed: committed or rolled back, live = :dat-<current>
  local cur
  cur=$(st "s.get('current')")
  [ "$cur" = "$V2" ] || [ "$(st "s.get('current') == '$V1' and '$V2' in s.get('failed', {})")" = true ] \
    || fail "neither committed nor rolled back: $(st s)"
  [ "$(st "s.get('repair') is None")" = true ] || fail "in repair: $(st s)"
  [ "$(ids)" = "$(ids "dat-$cur")" ] || fail "live tags aren't :dat-$cur"
  units_active || fail "units not active"
  note "ended on $cur, live = :dat-$cur"
}

# `applying`: kill -9 of the apply unit after each of its steps; the next start resumes or rolls back.
case_applying_kill() {
  local m t0
  for m in "${MARKERS[@]}"; do
    reset_worker "$V1"
    t0=$(now_c)
    wait_probe "$V2" "updating dat to $V2" 60 >/dev/null
    kill_apply_after "$m" "$t0"
    echo "  killed after '$m':"
    hello_while_applying
    wait_st "s.get('attempt') is None" 600 "the apply killed after '$m' to end"
    ended_consistently
  done
}

# `applying`: the relay unreachable during the health window; the laptop on the direct path.
case_relay_down() {
  reset_worker "$V1"
  ow '"$WDAT" --root "$W" worker connector relay init ws://127.0.0.1:9 >/dev/null'
  wait_probe "$V1" "welcome:" 60 >/dev/null
  local t0
  t0=$(now_c)
  wait_probe "$V2" "updating dat to $V2" 60 >/dev/null
  wait_commit "$V2"
  journal dat-worker-update dat-worker-connector "$t0" | ce_in python3 -I -c '
import sys
lines = sys.stdin.read().splitlines()
restart = next((i for i, l in enumerate(lines) if "restart dat-worker-connector.service" in l), None)
commit = next((i for i, l in enumerate(lines) if "commit: the health marker is there" in l), None)
down = [i for i, l in enumerate(lines) if "relay unreachable" in l]
ok = restart is not None and commit is not None and any(restart < i < commit for i in down)
print("relay unreachable between the connector restart and the commit" if ok else "not found", file=sys.stderr)
sys.exit(0 if ok else 1)' || fail "the log doesn't show the relay unreachable during the health window"
  note "relay ws://127.0.0.1:9 unreachable during the health window; committed to $V2 over the direct path"
}

# Crash before the swap: the connector killed with every image staged; resumed without rebuilding.
case_crash_before_swap() {
  reset_worker "$V1"
  op_start "$V1" cs-1 "$LONG"
  wait_op_running cs-1
  wait_probe "$V2" "waiting for 1 job" "$BUILD_WAIT" >/dev/null
  local id staged live tk
  id=$(st "s['attempt']['id']") staged=$(st "sorted(s['attempt']['staged'])") live=$(ids)
  [ "$(st "len(s['attempt']['staged'])")" = 5 ] || fail "not every image staged: $staged"
  tk=$(now_c)
  ow 'systemctl --user kill -s KILL dat-worker-connector'
  sleep 8
  wait_probe "$V1" "welcome:" 90 >/dev/null
  [ "$(st "s['attempt']['id'] == '$id' and s['current'] == '$V1' and not s.get('failed')")" = true ] || fail "after the kill: $(st s)"
  [ "$(st "sorted(s['attempt']['staged'])")" = "$staged" ] || fail "the staged tags changed"
  [ "$(ids)" = "$live" ] || fail "a live tag moved before step 4"
  op_follow "$V1" cs-1 "$LONG"
  wait_op_done cs-1 $((LONG + 120))
  wait_commit "$V2"
  [ -z "$(tag_events_since "$tk" ':staging-')" ] || fail "rebuilt after the kill: $(tag_events_since "$tk" ':staging-')"
  note "attempt $id kept its five staged images (no :staging- tag event after the kill), live and current unchanged until the swap"
}

# Superseding: a hello for .3 during .2's drain; an owner's --to .2 survives .1's probes.
case_supersede() {
  reset_worker "$V1"
  op_start "$V1" sp-1 "$LONG"
  wait_op_running sp-1
  wait_probe "$V2" "waiting for 1 job" "$BUILD_WAIT" >/dev/null
  local id staged t end
  id=$(st "s['attempt']['id']") staged=$(st "' '.join(s['attempt']['staged'])")
  [ -n "$staged" ] || fail "the drained attempt has no staged image"
  wait_probe "$V3" "updating dat to $V3" 60 >/dev/null
  wait_st "(s.get('attempt') or {}).get('to') == '$V3' and s['attempt']['id'] != '$id'" 60 "the attempt to $V3"
  end=$((SECONDS + 60))
  for t in $staged; do
    while ce docker image inspect -f x "$t" >/dev/null 2>&1; do
      ((SECONDS < end)) || fail "$t of the abandoned attempt is still there"
      sleep 1
    done
  done
  [ "$(st "'$V2' not in s.get('failed', {})")" = true ] || fail "a failed mark for $V2"
  wait_op_done sp-1 $((LONG + 120))
  wait_commit "$V3"
  note "the .2 attempt $id abandoned (its staging tags gone, no mark), then $V3 applied"
}

case_owner_to() {
  reset_worker "$V1"
  local out id end
  op_start "$V1" ot-1 60 # keeps the owner's optional drain waiting for a while
  wait_op_running ot-1
  out=$(ow "\"\$WDAT\" --root \"\$W\" worker update --to $V2 2>&1") || fail "dat worker update --to: $out"
  id=$(st "s['attempt']['id']")
  [ "$(st "s['attempt']['by']")" = owner ] || fail "not the owner's attempt"
  # Probes from the compatible .1 laptop while the attempt fetches, builds or drains (after the commit a .1
  # hello would start the return to .1, which is another case).
  local n=0
  end=$((SECONDS + BUILD_WAIT))
  while [ "$(st "(s.get('attempt') or {}).get('step') in ('fetching', 'building', 'draining')")" = true ]; do
    out=$(probe "$V1") || true
    [[ $out == welcome:* ]] || [ "$(st "(s.get('attempt') or {}).get('step') in ('fetching', 'building', 'draining')")" != true ] \
      || fail "laptop $V1 was refused during the owner's update: $out"
    n=$((n + 1))
    [ "$(st "(s.get('attempt') or {'id': '$id'})['id'] == '$id'")" = true ] || fail "a probe from $V1 superseded it: $(st s)"
    ((SECONDS < end)) || fail "the owner's update didn't end"
    sleep 2
  done
  wait_commit "$V2" 600
  wait_op_done ot-1 60
  [ "$n" -gt 0 ] || fail "the owner's attempt passed its build before any probe"
  note "the owner's attempt $id to $V2 kept through $n probes from $V1 (each welcomed), then committed"
}

# Going back: auto off → auto_update_off; on → back to the retained .1 without a build.
case_going_back() {
  reset_worker "$V1"
  local old t0 out
  old=$(ids "dat-$V1")
  wait_probe "$V2" "updating dat to $V2" 60 >/dev/null
  wait_commit "$V2"
  worker_profile false
  out=$(wait_probe "$V1" "must run \`dat worker update\`" 60)
  [ "$(st "s.get('attempt') is None")" = true ] || fail "an attempt with auto off"
  note "auto off, laptop $V1: $out"
  worker_profile true
  t0=$(now_c)
  out=$(wait_probe "$V1" "updating dat to $V1" 60)
  note "laptop $V1: $out"
  local end=$((SECONDS + BUILD_WAIT))
  until [ "$(st "s.get('current') == '$V1' and s.get('attempt') is None")" = true ]; do
    [ "$(st "s.get('attempt') is None or (s['attempt'].get('back') and not s['attempt'].get('staged'))")" = true ] \
      || fail "the return builds: $(st s)"
    ((SECONDS < end)) || fail "no return to $V1"
    sleep 1
  done
  [ "$(ids "dat-$V1")" = "$old" ] && [ "$(ids)" = "$old" ] || fail "$V1's images changed"
  [ -z "$(tag_events_since "$t0" ':staging-')" ] || fail "staging builds during the return"
  note "back on $V1 with its retained images (ids unchanged, no staging build)"
}

case_laptop_older() {
  reset_worker "$V3"
  wait_probe "$V4" "updating dat to $V4" 60 >/dev/null
  wait_commit "$V4"
  local out
  out=$(wait_probe "$V3" "update dat on this laptop to $V4" 60)
  [ "$(st "s.get('attempt') is None and s.get('current') == '$V4'")" = true ] || fail "an attempt: $(st s)"
  note "on $V4 (no rollback), laptop $V3: $out"
}

# `setup --local` on an installed worker: against a v2 daemon.
case_setup_v2() {
  wipe
  worker_profile true
  ow 'mkdir -p ~/.config/systemd/user && printf "[Unit]\nDescription=dat worker daemon for %s\n\n[Service]\nExecStart=/home/owner/v2/dat --root %s worker daemon\nRestart=on-failure\n\n[Install]\nWantedBy=default.target\n" "$W" "$W" > ~/.config/systemd/user/dat-worker.service && systemctl --user daemon-reload && systemctl --user start dat-worker'
  local out end=$((SECONDS + 60))
  until ow 'test -S "$W/data/worker/daemon.sock"'; do ((SECONDS < end)) || fail "the v2 daemon didn't start"; sleep 1; done
  out=$(setup_local "$V1") || true
  ! setup_ok "$out" && [[ $out == *"a dat worker daemon without self-update runs here"* ]] || fail "not refused with the conversion text: $(tail -5 <<<"$out")"
  note "refused: $(grep -o 'a dat worker daemon without self-update runs here[^"]*' <<<"$out" | head -1 | cut -c1-120)…"
  ow 'systemctl --user stop dat-worker'
  out=$(setup_local "$V1") || true
  setup_ok "$out" && [[ $out == *"replaced dat-worker.service"* ]] || fail "conversion: $(tail -8 <<<"$out")"
  units_active || fail "units not active after the conversion"
  pair
  wait_probe "$V2" "updating dat to $V2" 60 >/dev/null
  wait_commit "$V2"
  note "converted (dat-worker.service replaced), then updated to $V2 by itself"
}

# From a release on a worker installed from a checkout (a dev build).
case_setup_checkout() {
  wipe
  worker_profile true
  local out
  out=$(ow '"$(src dev)/target/release/dat" --root "$W" worker setup --local --systemd --json --yes 2>&1') || true
  setup_ok "$out" && [[ $out == *"a checkout at"* ]] || fail "the checkout install: $(tail -8 <<<"$out")"
  pair "\$(src dev)/target/release/dat"
  out=$(setup_local "$V1") || true
  setup_ok "$out" && [[ $out == *"replaced"* && $out == *"drained"* ]] || fail "the release over the checkout: $(tail -8 <<<"$out")"
  wait_probe "$V2" "updating dat to $V2" 60 >/dev/null
  wait_commit "$V2"
  note "the checkout install drained, its units replaced, then updated to $V2 by itself"
}

# With a running op: refused after its build, nothing live changed, no staging tag, no drain left.
case_setup_busy() {
  reset_worker "$V1"
  local before out
  before=$(ids)
  op_start "$V1" sb-1 "$LONG"
  wait_op_running sb-1
  out=$(setup_local "$V2") || true
  ! setup_ok "$out" && [[ $out == *"has 1 running jobs"* ]] || fail "not refused for the running op: $(tail -5 <<<"$out")"
  [ "$(ids)" = "$before" ] && [ "$(st "s.get('current')")" = "$V1" ] || fail "something live changed"
  [ -z "$(staging_tags)" ] || fail "staging tags left: $(staging_tags)"
  out=$(op_sync "$V1" sb-2 3)
  [ "$(op_exit sb-2)" = 0 ] || fail "a drain was left: $out"
  wait_op_done sb-1 $((LONG + 120))
  note "refused after its build, live and current unchanged, no staging tag, the next start ran, sb-1 done"
}

# A Ctrl-C during the build (a hung mirror); an incompatible hello meanwhile gets updating {}.
case_setup_interrupt() {
  reset_worker "$V1"
  local before out end
  before=$(ids)
  mirror drop
  ow "systemd-run --user --quiet --collect --unit=e2e-setup -p StandardOutput=append:\$E/setup.out -p StandardError=append:\$E/setup.out \"\$(src $V8)/target/release/dat\" --root \"\$W\" worker setup --local --json --yes"
  end=$((SECONDS + 300))
  until ow 'grep "\"step\":\"images\"" "$E/setup.out" 2>/dev/null | grep -q "\"state\":\"run\""'; do
    ((SECONDS < end)) || fail "setup --local never started building: $(ow 'tail -5 "$E/setup.out"')"
    sleep 1
  done
  out=$(wait_probe "$V2" "being updated by its owner" 60)
  [ "$(st "s.get('attempt') is None")" = true ] || fail "an attempt started during the install"
  note "during the install, laptop $V2: $out (no attempt)"
  ow 'systemctl --user kill -s INT e2e-setup'
  end=$((SECONDS + 60))
  while ow 'systemctl --user is-active --quiet e2e-setup'; do ((SECONDS < end)) || fail "setup ignored the Ctrl-C"; sleep 1; done
  mirror open
  [ "$(ids)" = "$before" ] && [ "$(st "s.get('current')")" = "$V1" ] || fail "live tags or current changed"
  units_active || fail "units stopped"
  out=$(op_sync "$V1" si-1 3)
  [ "$(op_exit si-1)" = 0 ] || fail "a drain remains: $out"
  note "after the Ctrl-C: live tags and current unchanged, the next start ran"
}

# A kill of the CLI after the drain is granted and before the stop: the drain goes with its session.
# setup --local runs with a `systemctl` shim first on its PATH that holds `systemctl --user stop …` (its
# step-4 stop, right after the grant), so the kill lands exactly there; nothing is stopped.
case_setup_kill() {
  reset_worker "$V1"
  local out end
  ow 'mkdir -p "$E/shim" && rm -f "$E/shim.log" && printf "%s\n" "#!/bin/bash" \
      "if [ \"\$1 \$2\" = \"--user stop\" ]; then echo \"\$*\" >> $E/shim.log; sleep 600; fi" "exec /usr/bin/systemctl \"\$@\"" \
      > "$E/shim/systemctl" && chmod +x "$E/shim/systemctl"'
  ow "systemd-run --user --quiet --collect --unit=e2e-setup -p Environment=PATH=\$E/shim:/usr/local/bin:/usr/bin:/bin \
      -p StandardOutput=append:\$E/setup.out -p StandardError=append:\$E/setup.out \
      \"\$(src $V2)/target/release/dat\" --root \"\$W\" worker setup --local --json --yes"
  end=$((SECONDS + BUILD_WAIT))
  until ow 'test -s "$E/shim.log"'; do
    ow 'systemctl --user is-active --quiet e2e-setup' || fail "setup --local ended before its stop: $(ow 'tail -5 "$E/setup.out"')"
    ((SECONDS < end)) || fail "setup --local never reached its stop: $(ow 'tail -5 "$E/setup.out"')"
    sleep 1
  done
  note "held at: $(ow 'cat "$E/shim.log"')"
  ow 'systemctl --user kill -s KILL e2e-setup; true'
  units_active || fail "the units were stopped"
  out=$(op_sync "$V1" sk-1 3) || true
  [ "$(op_exit sk-1)" = 0 ] || fail "a drain remains after the kill: $out"
  [ "$(st "s.get('current')")" = "$V1" ] || fail "current changed"
  note "killed after the grant: units running, current $V1, the next start ran"
}

case_setup_attempt_open() {
  reset_worker "$V1"
  op_start "$V1" so-1 "$LONG"
  wait_op_running so-1
  wait_probe "$V2" "waiting for 1 job" "$BUILD_WAIT" >/dev/null
  local out
  out=$(setup_local "$V2") || true
  ! setup_ok "$out" && [[ $out == *"an update to $V2 is in progress"* ]] || fail "not refused: $(tail -5 <<<"$out")"
  wait_op_done so-1 $((LONG + 120))
  wait_commit "$V2"
  note "refused while the attempt to $V2 was open; the attempt then applied"
}

# --- 6. run --------------------------------------------------------------------------------------

PASSED=() FAILED=()
run_case() { # <name> <function>
  selected "$1" || [ "$1" = install ] || return 0
  echo "=== $1"
  rm -f "$WHY"
  set +e
  (set -euo pipefail; "$2")
  local rc=$?
  set -e
  if [ "$rc" = 0 ]; then
    PASSED+=("$1")
    echo "PASS $1"
  else
    FAILED+=("$1")
    echo "FAIL $1: $(cat "$WHY" 2>/dev/null || echo "a command failed (exit $rc)")"
    dump_logs
  fi
}

run_case install case_install
run_case happy case_happy
run_case drain case_drain
run_case now case_now
run_case optional case_optional
run_case drain-restarts case_drain_restarts
run_case repair case_repair
run_case rollback case_rollback
run_case late-health case_late_health
run_case build-fail case_build_fail
run_case build-transient case_build_transient
run_case unreachable case_unreachable
run_case not-auto case_not_auto
run_case applying-hello case_applying_hello
run_case applying-kill case_applying_kill
run_case relay-down case_relay_down
run_case crash-before-swap case_crash_before_swap
run_case supersede case_supersede
run_case owner-to case_owner_to
run_case going-back case_going_back
run_case laptop-older case_laptop_older
run_case setup-v2 case_setup_v2
run_case setup-checkout case_setup_checkout
run_case setup-busy case_setup_busy
run_case setup-interrupt case_setup_interrupt
run_case setup-kill case_setup_kill
run_case setup-attempt-open case_setup_attempt_open

echo "passed: ${PASSED[*]:-none}"
echo "failed: ${FAILED[*]:-none}"
[ "${#FAILED[@]}" = 0 ]
