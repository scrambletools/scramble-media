#!/bin/bash
# others.sh PREFIX: our FFmpeg's encryption against others', over SRT and TLS and in files.
set -euo pipefail

prefix=$(cd "${1:?usage: others.sh PREFIX}" && pwd)
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'kill $(jobs -p) 2>/dev/null || true; rm -rf "$work"' EXIT
cd "$work"
clang -I"$prefix/include" "$here/copy.c" -L"$prefix/lib" -lavformat -lavutil -Wl,-rpath,"$prefix/lib" -o copy
clang -I"$prefix/include" "$here/packets.c" -L"$prefix/lib" -lavformat -lavcodec -lavutil -Wl,-rpath,"$prefix/lib" -o packets
clang "$here/send.c" $(pkg-config --cflags --libs srt) -o send
head -c 400000 /dev/urandom >sent
same() { cmp sent "$1" && echo "ok: $2" || { wc -c sent "$1"; echo "failed: $2" >&2; exit 1; }; }

port=9700
for bytes in 16 24 32; do
    secret="passphrase=correct-horse-battery&pbkeylen=$bytes&latency=1000"
    port=$((port + 1))
    timeout 30 srt-live-transmit -q "srt://:$port?mode=listener&$secret" file://con >theirs &
    sleep 1
    timeout 30 ./copy sent "srt://127.0.0.1:$port?mode=caller&$secret"
    sleep 2
    kill %% 2>/dev/null || true
    wait %% 2>/dev/null || true
    same theirs "SRT to OpenSSL, AES-$((bytes * 8))"

    port=$((port + 1))
    timeout 30 ./copy "srt://127.0.0.1:$port?mode=listener&$secret" ours &
    sleep 1
    timeout 30 ./send sent $port correct-horse-battery $bytes
    wait %%
    same ours "SRT from OpenSSL, AES-$((bytes * 8))"
done

port=$((port + 1))
timeout 20 srt-live-transmit -q "srt://:$port?mode=listener&passphrase=correct-horse-battery" file://con >theirs &
sleep 1
if timeout 15 ./copy sent "srt://127.0.0.1:$port?mode=caller&passphrase=another-horse-battery"; then
    echo "SRT took a wrong password" >&2
    exit 1
fi
kill %% 2>/dev/null || true
wait %% 2>/dev/null || true
echo "ok: SRT refuses a wrong password"

key=00112233445566778899aabbccddeeff
make() { ffmpeg -v error -y "$@"; }
make -f lavfi -i testsrc2=duration=3:size=320x240 -c:v mpeg4 clear.mp4
make -i clear.mp4 -c copy -encryption_scheme cenc-aes-ctr -encryption_key $key -encryption_kid $key sealed.mp4
[ "$(./packets sealed.mp4 decryption_key $key)" = "$(./packets clear.mp4)" ]
[ "$(./packets sealed.mp4)" != "$(./packets clear.mp4)" ]
echo "ok: an encrypted MP4"
printf "$(sed 's/../\\x&/g' <<<$key)" >hls.key
printf 'hls.key\nhls.key\n' >hls.txt
make -i clear.mp4 -c copy -hls_time 1 -hls_list_size 0 clear.m3u8
make -i clear.mp4 -c copy -hls_time 1 -hls_list_size 0 -hls_key_info_file hls.txt sealed.m3u8
grep -q AES-128 sealed.m3u8
[ "$(./packets sealed.m3u8 allowed_extensions ALL)" = "$(./packets clear.m3u8)" ]
echo "ok: encrypted HLS"

openssl req -x509 -newkey rsa:2048 -nodes -subj /CN=localhost -addext subjectAltName=DNS:localhost \
    -days 2 -keyout key.pem -out cert.pem 2>/dev/null
openssl s_server -quiet -WWW -key key.pem -cert cert.pem -accept 9443 &
sleep 1
./copy https://localhost:9443/sent unchecked tls_verify 0
same unchecked "HTTPS from OpenSSL"
if ./copy https://localhost:9443/sent refused tls_verify 1 2>/dev/null; then
    echo "a certificate nobody signed was accepted" >&2
    exit 1
fi
echo "ok: HTTPS refuses a certificate nobody signed"
address=https://raw.githubusercontent.com/scrambletools/scramble-media/main/README.md
curl -sSf "$address" >sent
./copy "$address" web tls_verify 1
same web "HTTPS from the web"
