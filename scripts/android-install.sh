#!/usr/bin/env bash
# Builds the Android app and installs it over adb, then starts it.
#   scripts/android-install.sh [debug|release]
# Installs on every device `adb devices` lists (USB, Wi-Fi debugging, emulators), or only on
# $ANDROID_SERIAL. An x86_64 device (the emulator) adds its ABI to the build. An update keeps
# the app's data, so the phone stays paired; it never uninstalls.
set -euo pipefail

cd "$(dirname "$0")/.."

mode="${1:-debug}"
case "$mode" in
  debug | release) ;;
  *)
    echo "usage: $0 [debug|release]" >&2
    exit 2
    ;;
esac

adb="${ANDROID_HOME:-$HOME/Android/Sdk}/platform-tools/adb"
[ -x "$adb" ] || adb=adb
if [ -n "${ANDROID_SERIAL:-}" ]; then
  serials=("$ANDROID_SERIAL")
else
  mapfile -t serials < <("$adb" devices | awk 'NR > 1 && $2 == "device" { print $1 }')
fi
if [ ${#serials[@]} -eq 0 ]; then
  echo "android-install: no device: plug one in, pair Wi-Fi debugging (adb pair / adb connect), or start the emulator" >&2
  exit 1
fi

targets=aarch64
for s in "${serials[@]}"; do
  case "$("$adb" -s "$s" shell getprop ro.product.cpu.abi | tr -d '\r')" in
    x86_64) targets="aarch64 x86_64" ;;
    arm64-v8a) ;;
    "") echo "android-install: $s doesn't answer" >&2; exit 1 ;;
    *) echo "android-install: $s is $("$adb" -s "$s" shell getprop ro.product.cpu.abi | tr -d '\r'), which this app isn't built for" >&2; exit 1 ;;
  esac
done

out=$(DAT_ANDROID_TARGETS="$targets" scripts/android-build.sh "$mode" | tee /dev/stderr | tail -1)
apk=$(sed -n 's/^android-build: \(.*\) ([^)]*)$/\1/p' <<<"$out")
[ -f "$apk" ] || { echo "android-install: no APK in the build output" >&2; exit 1; }

failed=0
for s in "${serials[@]}"; do
  name="$s ($("$adb" -s "$s" shell getprop ro.product.model | tr -d '\r'))"
  if res=$("$adb" -s "$s" install -r "$apk" 2>&1); then
    "$adb" -s "$s" shell monkey -p io.github.stastkajan.dat -c android.intent.category.LAUNCHER 1 >/dev/null 2>&1 || true
    echo "android-install: installed and started on $name"
  else
    failed=1
    echo "android-install: $name: $(tail -1 <<<"$res")" >&2
    if grep -q UPDATE_INCOMPATIBLE <<<"$res"; then
      echo "  the installed app is signed with another key (debug vs release, or another machine's debug key)." >&2
      echo "  Uninstalling it (adb -s $s uninstall io.github.stastkajan.dat) deletes its pairing: pair again afterwards." >&2
    fi
  fi
done
exit "$failed"
