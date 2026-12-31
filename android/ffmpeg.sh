#!/bin/bash
# An LGPL FFmpeg, from unchanged, hash-checked sources.
set -euo pipefail

version=9.1
sha256=1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433
openssl=3.5.8
openssl_sha256=a8f84a39918ec6415ce765d9b429d313ba97b8143169c172e734b9514464f5b2
dav1d=1.6.0
dav1d_sha256=5df52713ac44bb3465aa423ff6000974a783ff09d6b0bff4099488ea30bdc061
opus=1.6.1
opus_commit=22244de5a79bd1d6d623c32e72bf1954b56235be
# Calls code their sound with libopus, which other apps can do without.
usage="usage: ffmpeg.sh arm64-v8a|x86_64 PREFIX [opus]"
abi=${1:?$usage}
prefix=${2:?$usage}
with=${3:-}
[ -z "$with" ] || [ "$with" = opus ] || { echo "$usage" >&2; exit 2; }
. "$(dirname "$0")/ndk.sh"

mkdir -p "$prefix"
prefix=$(cd "$prefix" && pwd)

fetch() {
    [ -f "$prefix/$1" ] || curl -sSLf --retry 3 --retry-all-errors -o "$prefix/$1" "$3"
    echo "$2  $prefix/$1" | sha256sum -c - >/dev/null || {
        echo "ffmpeg.sh: $1 is not the release" >&2
        rm -f "$prefix/$1"
        exit 1
    }
}
fetch "ffmpeg-$version.tar.xz" "$sha256" \
    "https://ffmpeg.org/releases/ffmpeg-$version.tar.xz"
fetch "openssl-$openssl.tar.gz" "$openssl_sha256" \
    "https://github.com/openssl/openssl/releases/download/openssl-$openssl/openssl-$openssl.tar.gz"
fetch "dav1d-$dav1d.tar.bz2" "$dav1d_sha256" \
    "https://code.videolan.org/videolan/dav1d/-/archive/$dav1d/dav1d-$dav1d.tar.bz2"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
tar -xf "$prefix/ffmpeg-$version.tar.xz" -C "$work"
tar -xf "$prefix/openssl-$openssl.tar.gz" -C "$work"
tar -xf "$prefix/dav1d-$dav1d.tar.bz2" -C "$work"

cd "$work/openssl-$openssl"
case $abi in
    arm64-v8a) platform=android-arm64 ;;
    x86_64) platform=android-x86_64 ;;
esac
PATH="$tools:$PATH" ANDROID_NDK_ROOT="$ndk" ./Configure "$platform" \
    "-D__ANDROID_API__=$api" --prefix="$work/openssl" --libdir=lib \
    no-shared no-tests no-apps no-docs no-engine no-legacy >/dev/null
PATH="$tools:$PATH" ANDROID_NDK_ROOT="$ndk" make -s -j"$(nproc)" build_libs
PATH="$tools:$PATH" ANDROID_NDK_ROOT="$ndk" make -s install_dev >/dev/null

cd "$work/dav1d-$dav1d"
cat >"$work/cross.txt" <<END
[binaries]
c = '$tools/$target$api-clang'
ar = '$tools/llvm-ar'
strip = '$tools/llvm-strip'
[host_machine]
system = 'android'
cpu_family = '$arch'
cpu = '$arch'
endian = 'little'
END
assembly=true
if [ "$arch" = x86_64 ]; then assembly=false; fi
meson setup build --cross-file "$work/cross.txt" --prefix "$work/dav1d" --libdir lib \
    --buildtype release --default-library static -Denable_tools=false \
    -Denable_tests=false "-Denable_asm=$assembly" >/dev/null
ninja -C build install >/dev/null

cd "$work/ffmpeg-$version"

options=(
    --disable-autodetect
    --disable-debug
    --disable-doc
    --disable-programs
    --disable-static
    --enable-shared
    --enable-jni
    --enable-libdav1d
    --enable-mediacodec
    --enable-openssl
    --enable-pthreads
    --enable-zlib
)
if [ "$arch" = x86_64 ]; then options+=(--disable-x86asm); fi
if [ "$with" = opus ]; then
    git init -q "$work/opus"
    git -C "$work/opus" fetch -q --depth 1 https://github.com/xiph/opus "$opus_commit"
    git -C "$work/opus" checkout -q FETCH_HEAD
    cmake -S "$work/opus" -B "$work/opus-build" -DCMAKE_BUILD_TYPE=Release \
        "-DCMAKE_TOOLCHAIN_FILE=$ndk/build/cmake/android.toolchain.cmake" \
        "-DANDROID_ABI=$abi" "-DANDROID_PLATFORM=$api" "-DOPUS_PACKAGE_VERSION=$opus" \
        -DCMAKE_INSTALL_PREFIX="$work/opus-installed" -DCMAKE_INSTALL_LIBDIR=lib \
        -DBUILD_SHARED_LIBS=OFF -DOPUS_BUILD_PROGRAMS=OFF -DOPUS_BUILD_TESTING=OFF >/dev/null
    cmake --build "$work/opus-build" -j "$(nproc)" >/dev/null
    cmake --install "$work/opus-build" >/dev/null
    mkdir -p "$prefix/licenses"
    cp "$work/opus/COPYING" "$prefix/licenses/Opus.txt"
    options+=(--enable-libopus)
fi
PKG_CONFIG_LIBDIR="$work/openssl/lib/pkgconfig:$work/dav1d/lib/pkgconfig:$work/opus-installed/lib/pkgconfig" ./configure --prefix="$prefix" \
    --pkg-config=pkg-config --pkg-config-flags=--static \
    --enable-cross-compile --target-os=android --arch="$arch" \
    --cc="$tools/$target$api-clang" --cxx="$tools/$target$api-clang++" \
    --ar="$tools/llvm-ar" --nm="$tools/llvm-nm" --ranlib="$tools/llvm-ranlib" \
    --strip="$tools/llvm-strip" --sysroot="$sysroot" \
    "${options[@]}" || { tail -n 40 ffbuild/config.log >&2; exit 1; }
make -j"$(nproc)"
make install

mkdir -p "$prefix/licenses"
cp COPYING.LGPLv2.1 LICENSE.md "$prefix/licenses/"
cp "$work/openssl-$openssl/LICENSE.txt" "$prefix/licenses/OpenSSL.txt"
cp "$work/dav1d-$dav1d/COPYING" "$prefix/licenses/dav1d.txt"
printf '%s\n' "${options[@]}" >"$prefix/options.txt"
echo "$version" >"$prefix/version.txt"
