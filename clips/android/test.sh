#!/bin/bash
# Tries clips in an emulator: test.sh APK OUT
set -euo pipefail

apk=${1:?usage: test.sh APK OUT}
out=${2:?usage: test.sh APK OUT}
mkdir -p "$out"
image="system-images;android-${ANDROID_API:-35};google_apis;x86_64"
bin="$ANDROID_HOME/cmdline-tools/latest/bin"
adb=${ADB:-$ANDROID_HOME/platform-tools/adb}
app=tools.scramble.clips
export ANDROID_AVD_HOME="$HOME/.android/avd"
mkdir -p "$ANDROID_AVD_HOME"

printf 'y\n%.0s' {1..50} | "$bin/sdkmanager" --install emulator platform-tools "$image" >/dev/null
echo no | "$bin/avdmanager" create avd --force --name clips --package "$image" --device pixel_7
# With these the emulator ends as soon as Android 9 gives it a camera's picture.
features=()
[ "${ANDROID_API:-35}" -ge 29 ] || features=(-feature -YUVCache,-YUV420888toNV21)
"$ANDROID_HOME/emulator/emulator" -avd clips -no-window -no-snapshot -no-boot-anim -gpu swiftshader_indirect \
    -camera-back emulated -camera-front emulated "${features[@]}" >"$out/emulator.txt" 2>&1 &
emulator=$!
trap 'kill "$emulator" ${log:+"$log"} 2>/dev/null || true' EXIT
ADB_WAIT=300 "$adb" wait-for-device
for _ in $(seq 150); do
    [ "$(ADB_WAIT=10 "$adb" shell getprop sys.boot_completed | tr -d '\r')" = 1 ] && break
    sleep 2
done
sleep 10
ADB_WAIT=180 "$adb" install "$apk"
for permission in CAMERA RECORD_AUDIO; do
    "$adb" shell pm grant "$app" "android.permission.$permission"
done
"$adb" logcat -c || true
ADB_WAIT=900 "$adb" logcat >"$out/log.txt" 2>/dev/null &
log=$!
"$adb" shell am start -W -n "$app/android.app.NativeActivity"
said() { sed -n 's/^.* clips *: //p' "$out/log.txt" | tr -d '\r'; }
for _ in $(seq 200); do
    said | grep -qx done && break
    if ! kill -0 "$emulator" 2>/dev/null; then
        said
        echo "the emulator itself ended:"
        tail -n 40 "$out/emulator.txt"
        exit 1
    fi
    "$adb" shell pidof "$app" >/dev/null || break
    sleep 2
done
said
for line in $(grep -an 'nothing for' "$out/log.txt" | cut -d: -f1 | awk '$1>last+400{print; last=$1}' | head -4); do
    echo "== around line $line"
    sed -n "$((line - 90)),$((line + 25))p" "$out/log.txt" | grep -avE 'chatty|GnssHAL|Finsky' | cut -c7-200
done
exit 0
for name in back front drawn; do
    "$adb" exec-out run-as "$app" cat "files/$name.mp4" >"$out/$name.mp4"
    echo "== $name.mp4"
    ffprobe -v error -show_entries stream=codec_name,width,height,duration,nb_frames,channels -of csv=p=0 "$out/$name.mp4" || true
    ffmpeg -v error -y -ss 1 -i "$out/$name.mp4" -frames:v 1 -vf scale=240:-1 "$out/$name.jpg" && base64 -w 0 "$out/$name.jpg" && echo
done
if ! said | grep -qx done || said | grep -q '^FAIL'; then
    grep -E 'clips|DEBUG  |CameraDevice|ACodec|MPEG4Writer|AAudio' "$out/log.txt" | tail -n 150
    exit 1
fi
