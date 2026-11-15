#!/usr/bin/env bash
# Builds the signed Android APK (arm64) and, if a device/emulator is attached,
# installs it. Usage: scripts/android-build.sh [extra `tauri android build` args]
set -euo pipefail
cd "$(dirname "$0")/.."

export ANDROID_HOME="${ANDROID_HOME:-/Volumes/WorkDrive/Tools/android-sdk}"
export NDK_HOME="${NDK_HOME:-$ANDROID_HOME/ndk/28.2.13676358}"
export JAVA_HOME="${JAVA_HOME:-/opt/homebrew/opt/openjdk@21/libexec/openjdk.jdk/Contents/Home}"
ndk_bin="$NDK_HOME/toolchains/llvm/prebuilt/darwin-x86_64/bin"
# rustup's cargo (has the Android std) must win over Homebrew's; vendored
# OpenSSL needs the NDK's ar/ranlib.
export PATH="$(dirname "$(rustup which cargo)"):$ndk_bin:$PATH"
export AR_aarch64_linux_android="$ndk_bin/llvm-ar"
export RANLIB_aarch64_linux_android="$ndk_bin/llvm-ranlib"

npx tauri android build --apk --target aarch64 "$@"

apk=src-tauri/gen/android/app/build/outputs/apk/universal/release/app-universal-release.apk
echo "APK: $apk"
adb="$ANDROID_HOME/platform-tools/adb"
# Install on $ANDROID_SERIAL, else the first USB phone, else the only device.
serial="${ANDROID_SERIAL:-$("$adb" devices 2>/dev/null | awk 'NR>1 && $2=="device" && $1!~/^emulator-/ {print $1; exit}' || true)}"
if [ -n "$serial" ]; then
  "$adb" -s "$serial" install -r "$apk"
elif "$adb" get-state >/dev/null 2>&1; then
  "$adb" install -r "$apk"
fi
