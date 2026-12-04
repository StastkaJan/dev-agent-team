# Sourced by the android-*.sh scripts: the Android SDK, NDK and JDK env for cargo and Gradle.

export ANDROID_HOME="${ANDROID_HOME:-$HOME/Android/Sdk}"
if [ ! -d "$ANDROID_HOME" ]; then
  echo "android: no Android SDK at $ANDROID_HOME (set ANDROID_HOME)" >&2
  exit 1
fi
export NDK_HOME="${NDK_HOME:-$ANDROID_HOME/ndk/30.0.16248370}"
if [ ! -d "$NDK_HOME" ]; then
  echo "android: no NDK at $NDK_HOME (set NDK_HOME)" >&2
  exit 1
fi
if ! command -v pnpm >/dev/null; then
  echo "android: pnpm is not on PATH" >&2
  exit 1
fi
if ! rustup target list --installed 2>/dev/null | grep -qx aarch64-linux-android; then
  echo "android: the Rust target aarch64-linux-android is missing (rustup target add aarch64-linux-android)" >&2
  exit 1
fi
# ring's build script compiles C for the target (x86_64: emulator builds).
export PATH="$NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin:$PATH"
export CC_aarch64_linux_android=aarch64-linux-android24-clang
export AR_aarch64_linux_android=llvm-ar
export CC_x86_64_linux_android=x86_64-linux-android24-clang
export AR_x86_64_linux_android=llvm-ar

# Gradle needs a full JDK 21+ (with javac): JAVA_HOME if set, else the system JDK behind
# `java`, else /usr/lib/jvm, else ~/.jdks. Fedora's java-21-openjdk is only a runtime: install
# java-21-openjdk-devel.
JDK_MIN=21

# The major version of the JDK at $1, or nothing when it has no javac.
jdk_major() {
  [ -x "$1/bin/javac" ] || return 0
  "$1/bin/javac" -version 2>&1 | sed -n 's/^javac \([0-9]*\).*/\1/p'
}

need_jdk() {
  local home major candidates=()
  if [ -n "${JAVA_HOME:-}" ]; then
    major=$(jdk_major "$JAVA_HOME")
    if [ -z "$major" ] || [ "$major" -lt "$JDK_MIN" ]; then
      echo "android: JAVA_HOME=$JAVA_HOME is not a JDK $JDK_MIN+ with javac; point it at one (or unset it)" >&2
      exit 1
    fi
    return
  fi
  if command -v java >/dev/null; then
    candidates+=("$(dirname "$(dirname "$(readlink -f "$(command -v java)")")")")
  fi
  while IFS= read -r home; do candidates+=("${home%/}"); done < <(
    ls -d /usr/lib/jvm/*/ "$HOME"/.jdks/*/ 2>/dev/null | sort -rV)
  for home in "${candidates[@]}"; do
    major=$(jdk_major "$home")
    if [ -n "$major" ] && [ "$major" -ge "$JDK_MIN" ]; then
      export JAVA_HOME="$home"
      return
    fi
  done
  echo "android: no JDK $JDK_MIN+ with javac (sudo dnf install java-21-openjdk-devel, or set JAVA_HOME)" >&2
  exit 1
}
