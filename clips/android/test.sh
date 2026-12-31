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
cameras="-camera-back emulated -camera-front emulated"
case $TRY in
1 | 2) extra="-gpu swiftshader_indirect $cameras" ;;
3) extra="-gpu swiftshader_indirect -camera-back virtualscene -camera-front emulated" ;;
4) extra="-gpu swiftshader_indirect $cameras -feature -YUVCache,-YUV420888toNV21" ;;
esac
echo "try $TRY: $extra"
"$ANDROID_HOME/emulator/emulator" -avd clips -no-window -no-snapshot -no-boot-anim $extra -verbose >"$out/emulator.txt" 2>&1 &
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
last() { echo "== the emulator"; grep -avE "^emulator: (argv|config)|hw\\." "$out/emulator.txt" | tail -n 45 | cut -c1-300; }
if [ "$TRY" = 2 ]; then
    "$adb" shell pm list packages | grep -i camera || true
    for package in com.android.camera2 com.google.android.GoogleCamera; do
        for permission in CAMERA RECORD_AUDIO ACCESS_FINE_LOCATION ACCESS_COARSE_LOCATION READ_EXTERNAL_STORAGE WRITE_EXTERNAL_STORAGE; do
            "$adb" shell pm grant "$package" "android.permission.$permission" 2>/dev/null || true
        done
    done
    "$adb" shell am start -W -a android.media.action.STILL_IMAGE_CAMERA || true
    for _ in $(seq 20); do kill -0 "$emulator" 2>/dev/null || break; sleep 2; done
    if kill -0 "$emulator" 2>/dev/null; then echo "the emulator goes on with the phone's own camera app"; else echo "the emulator ended with the phone's own camera app"; fi
    timeout 20 "$adb" shell dumpsys media.camera | head -30 || true
    last
    exit 0
fi
ADB_WAIT=900 "$adb" logcat >"$out/log.txt" 2>/dev/null &
log=$!
"$adb" shell am start -W -n "$app/android.app.NativeActivity"
said() { sed -n 's/^.* clips *: //p' "$out/log.txt" | tr -d '\r'; }
for _ in $(seq 120); do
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
said | grep -qx done || { last; grep -aE "amera|DEBUG  " "$out/log.txt" | tail -n 40 | cut -c1-200; }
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
