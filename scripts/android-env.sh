# Sourced by the android-*.sh scripts: the Android SDK, NDK and JDK env for cargo and Gradle.

export ANDROID_HOME="${ANDROID_HOME:-$HOME/Android/Sdk}"
export NDK_HOME="${NDK_HOME:-$ANDROID_HOME/ndk/30.0.16248370}"
if [ ! -d "$NDK_HOME" ]; then
  echo "android: no NDK at $NDK_HOME (set NDK_HOME)" >&2
  exit 1
fi
# ring's build script compiles C for the target.
export PATH="$NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin:$PATH"
export CC_aarch64_linux_android=aarch64-linux-android24-clang
export AR_aarch64_linux_android=llvm-ar

# Gradle needs a full JDK (with javac): JAVA_HOME if set, else the system JDK behind `java`,
# else one in ~/.jdks (Fedora's java-21-openjdk is only a runtime without -devel).
need_jdk() {
  if [ -z "${JAVA_HOME:-}" ]; then
    local home candidates=()
    if command -v java >/dev/null; then
      candidates+=("$(dirname "$(dirname "$(readlink -f "$(command -v java)")")")")
    fi
    while IFS= read -r home; do candidates+=("$home"); done < <(ls -d "$HOME"/.jdks/*/ 2>/dev/null | sort -rV)
    for home in "${candidates[@]}"; do
      if [ -x "${home%/}/bin/javac" ]; then
        export JAVA_HOME="${home%/}"
        break
      fi
    done
  fi
  if [ ! -x "${JAVA_HOME:-}/bin/javac" ]; then
    echo "android: no JDK with javac (install java-21-openjdk-devel or set JAVA_HOME)" >&2
    exit 1
  fi
}
