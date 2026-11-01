#!/usr/bin/env bash
# Builds the Android APK and prints its path.
#   scripts/android-build.sh [debug|release|unsigned] [extra `tauri android build` args…]
# Builds arm64 only; DAT_ANDROID_TARGETS="aarch64 x86_64" also builds for the x86_64 emulator.
# debug (the default) is debug-signed. release signs with $DAT_ANDROID_KEYSTORE, else
# ~/.config/dat/android/release.jks; the password comes from DAT_ANDROID_KEYSTORE_PASSWORD.
# unsigned is a release build left for apksigner (CI signs in a separate step, so the build
# never sees the key). The keystore is never in the repo.
set -euo pipefail

cd "$(dirname "$0")/.."

mode="${1:-debug}"
extra=("${@:2}")
case "$mode" in
  debug | release) ;;
  unsigned) unset DAT_ANDROID_KEYSTORE DAT_ANDROID_KEYSTORE_PASSWORD ;;
  *)
    echo "usage: $0 [debug|release|unsigned]" >&2
    exit 2
    ;;
esac

. scripts/android-env.sh

if [ "$mode" = release ]; then
  keystore="${DAT_ANDROID_KEYSTORE:-$HOME/.config/dat/android/release.jks}"
  if [ ! -f "$keystore" ]; then
    cat >&2 <<EOF
android-build: no release keystore at $keystore. Create one (keep it and its password safe;
losing it means the app can't be updated in place):

  mkdir -p "$(dirname "$keystore")" && chmod 700 "$(dirname "$keystore")"
  keytool -genkeypair -v -keystore "$keystore" -alias dat -keyalg RSA -keysize 4096 -validity 10000

When keytool asks for the key password, press Enter to reuse the store password (the build
uses one password for both). Then export DAT_ANDROID_KEYSTORE_PASSWORD and run this again.
EOF
    exit 1
  fi
  if [ -z "${DAT_ANDROID_KEYSTORE_PASSWORD:-}" ]; then
    echo "android-build: set DAT_ANDROID_KEYSTORE_PASSWORD to the password of $keystore" >&2
    exit 1
  fi
  # Read by gen/android/app/build.gradle.kts.
  export DAT_ANDROID_KEYSTORE="$keystore"
fi
need_jdk

# DAT_ANDROID_TARGETS="aarch64 x86_64" adds the emulator's ABI (one APK holds both).
read -ra targets <<<"${DAT_ANDROID_TARGETS:-aarch64}"
for t in "${targets[@]}"; do
  if ! rustup target list --installed 2>/dev/null | grep -qx "$t-linux-android"; then
    echo "android-build: the Rust target $t-linux-android is missing (rustup target add $t-linux-android)" >&2
    exit 1
  fi
done
flags=(--apk --target "${targets[@]}")
if [ "$mode" = debug ]; then
  flags=(--debug "${flags[@]}")
  # Drop DWARF but keep symbols (panic backtraces still name functions): ~300 MB → ~35 MB.
  # Only this build sees the variable; desktop dev builds keep their debug info.
  export CARGO_PROFILE_DEV_STRIP=debuginfo
fi
# Incremental packaging can leave an orphaned copy of the old .so inside a reused APK.
rm -rf app/src-tauri/gen/android/app/build/outputs/apk
(cd app && pnpm tauri android build "${flags[@]}" ${extra[@]+"${extra[@]}"})

dir=$mode
if [ "$mode" = unsigned ]; then dir=release; fi
apk=$(find app/src-tauri/gen/android/app/build/outputs/apk -path "*/$dir/*.apk" -printf '%T@ %p\n' \
  | sort -rn | head -1 | cut -d' ' -f2-)
if [ -z "$apk" ]; then
  echo "android-build: no $dir APK found under app/src-tauri/gen/android/app/build/outputs/apk" >&2
  exit 1
fi
echo "android-build: $apk ($(du -h "$apk" | cut -f1))"
