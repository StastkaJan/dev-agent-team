# shellcheck shell=bash
# Sourced by scripts/worker-selfupdate-e2e.sh: the cases, one function each.
# The `ow '…'` and `ce bash -c '…'` strings run in the container's shell: their `$W`, `$E`, `$WDAT` expand there.
# shellcheck disable=SC2016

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
