# shellcheck shell=bash
# Sourced by scripts/worker-selfupdate-e2e.sh: the steps the cases are made of.
# The `ow '…'` and `ce bash -c '…'` strings run in the container's shell: their `$W`, `$E`, `$WDAT` expand there.
# shellcheck disable=SC2016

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
