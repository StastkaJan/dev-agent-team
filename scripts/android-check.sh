#!/usr/bin/env bash
# Compile check of the Android app (no APK, no linker): cargo check and clippy for
# aarch64-linux-android, and that none of the desktop-only crates reach the Android build.
set -euo pipefail

cd "$(dirname "$0")/.."

export ANDROID_HOME="${ANDROID_HOME:-$HOME/Android/Sdk}"
export NDK_HOME="${NDK_HOME:-$ANDROID_HOME/ndk/30.0.16248370}"
if [ ! -d "$NDK_HOME" ]; then
  echo "android-check: no NDK at $NDK_HOME (set NDK_HOME)" >&2
  exit 1
fi
# ring's build script compiles C for the target.
export PATH="$NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin:$PATH"
export CC_aarch64_linux_android=aarch64-linux-android24-clang
export AR_aarch64_linux_android=llvm-ar

target=aarch64-linux-android

cargo check -p dat-app --target "$target"
cargo clippy -p dat-app --target "$target" -- -D warnings

leaked=$(cargo tree -p dat-app --target "$target" -e normal | grep -E "rusqlite|dat-api|portable-pty|autostart" || true)
if [ -n "$leaked" ]; then
  echo "android-check: desktop-only crates in the Android build:" >&2
  echo "$leaked" >&2
  exit 1
fi
echo "android-check: ok"
