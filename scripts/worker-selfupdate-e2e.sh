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
# The apply unit's log lines (update/apply/mod.rs `say`), in order: the kill points of `applying-kill`.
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

source scripts/lib/worker-selfupdate/harness.sh
source scripts/lib/worker-selfupdate/cases.sh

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
