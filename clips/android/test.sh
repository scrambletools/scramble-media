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
trap 'kill "$emulator" ${log:+"$log"} ${hands:+"$hands"} 2>/dev/null || true' EXIT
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
said() { sed -n 's/^.* clips *: //p' "$out/log.txt" | tr -d '\r'; }
# The number is that of setWiredDeviceConnectionState in Android 9, whose emulator has a jack.
headset() {
    [ "${ANDROID_API:-35}" != 28 ] ||
        "$adb" shell su 0 service call audio 50 i32 -2147483632 i32 "$1" s16 '""' s16 headset s16 clips
}
help_out() {
    local done=0 asked
    while sleep 0.2; do
        asked=$(said | sed -n 's/^PLEASE //p' | sed -n "$((done + 1))p")
        [ -n "$asked" ] || continue
        done=$((done + 1))
        case $asked in
        turn*)
            "$adb" shell settings put system accelerometer_rotation 0
            "$adb" shell settings put system user_rotation 1
            ;;
        stand*) "$adb" shell settings put system user_rotation 0 ;;
        plug*) headset 1 ;;
        pull*) headset 0 ;;
        take*) "$adb" shell cmd media.camera set-uid-state "$app" idle ;;
        give*) "$adb" shell cmd media.camera reset-uid-state "$app" ;;
        leave*)
            "$adb" shell input keyevent HOME
            sleep 9
            "$adb" shell am start -n "$app/android.app.NativeActivity"
            ;;
        esac
    done
}
help_out </dev/null >"$out/help.txt" 2>&1 &
hands=$!
"$adb" shell am start -W -n "$app/android.app.NativeActivity"
for _ in $(seq 360); do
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
if [ "${ANDROID_API:-35}" = 28 ]; then
    grep -m 4 -i 'aaudio.*device' "$out/log.txt" || true
fi
for name in back front turned turned-front drawn headset taken; do
    "$adb" exec-out run-as "$app" cat "files/$name.mp4" >"$out/$name.mp4"
    echo "== $name.mp4"
    ffprobe -v error -show_entries stream=codec_name,width,height,duration,nb_frames,channels -of csv=p=0 "$out/$name.mp4" || true
    ffmpeg -v error -y -ss 1 -i "$out/$name.mp4" -frames:v 1 -vf scale=240:-1 "$out/$name.jpg" && base64 -w 0 "$out/$name.jpg" && echo
done
for name in back front turned turned-front; do
    "$adb" exec-out run-as "$app" cat "files/$name.ppm" >"$out/$name.ppm"
    echo "== $name.ppm"
    ffmpeg -v error -y -i "$out/$name.ppm" -vf scale=240:-1 "$out/$name.jpg" && base64 -w 0 "$out/$name.jpg" && echo
done
if ! said | grep -qx done || said | grep -q '^FAIL'; then
    "$adb" shell dumpsys media.camera | grep -E 'CONNECT|EVICT|REJECT' | tail -n 60 || true
    grep -E 'clips|DEBUG  |CameraDevice|ACodec|MPEG4Writer|AAudio' "$out/log.txt" | tail -n 150
    exit 1
fi
