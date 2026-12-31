#!/bin/bash
# Builds the app that test.sh runs: build.sh CARGO_SH APK, with scramble-ui's android/cargo.sh
set -euo pipefail

cargo=$(realpath "${1:?usage: build.sh CARGO_SH APK}")
apk=$(realpath -m "${2:?usage: build.sh CARGO_SH APK}")
here=$(dirname "$(realpath "$0")")
tools=$(printf '%s\n' "$ANDROID_HOME"/build-tools/* | sort -V | tail -n 1)
platform=$(printf '%s\n' "$ANDROID_HOME"/platforms/android-36*/android.jar | head -n 1)
work=$(mktemp -d)
trap 'rm -r "$work"' EXIT

cd "$here/.."
"$cargo" x86_64 build --release --example android
target=${CARGO_TARGET_DIR:-../target}
mkdir -p "$work/lib/x86_64" "$(dirname "$apk")"
cp "$target/x86_64-linux-android/release/examples/libandroid.so" "$work/lib/x86_64/"
"$tools/aapt2" link --manifest android/AndroidManifest.xml -I "$platform" -o "$work/clips.apk"
(cd "$work" && zip -qr clips.apk lib)
"$tools/zipalign" -f 4 "$work/clips.apk" "$apk"
keytool -genkeypair -keystore "$work/key" -storepass android -alias clips -keyalg RSA -dname CN=clips >/dev/null 2>&1
"$tools/apksigner" sign --ks "$work/key" --ks-pass pass:android "$apk"
