#!/bin/bash
# An FFmpeg whose encryption is all Apple's: shared for a Mac, static for an iPhone or iPad.
set -euo pipefail

version=9.1
sha256=1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433
srt=1.5.7
srt_sha256=017cd1e437ef2073a4dd10ddf7b55e86bc3d6ebac0393d13bd22f6a57055d32b
dav1d=1.6.0
dav1d_sha256=5df52713ac44bb3465aa423ff6000974a783ff09d6b0bff4099488ea30bdc061
opus=1.6.1
opus_commit=22244de5a79bd1d6d623c32e72bf1954b56235be
ciphers=bc0bf49cfbb8b02d32019bba8261b350

usage="usage: ffmpeg.sh macos[-arm64|-x86_64]|iphoneos|iphonesimulator PREFIX [dav1d] [opus] [srt] [-- OPTION...]"
platform=${1:?$usage}
prefix=${2:?$usage}
shift 2
with=" "
while [ $# -gt 0 ]; do
    case $1 in
        dav1d | opus | srt) with+="$1 " ;;
        --) shift; break ;;
        *) echo "$usage" >&2; exit 2 ;;
    esac
    shift
done
has() { [[ $with == *" $1 "* ]]; }

here=$(cd "$(dirname "$0")" && pwd)
host=$(uname -m)
case $platform in
    macos | macos-arm64 | macos-x86_64)
        sdk=macosx
        arch=${platform#macos}
        arch=${arch#-}
        arch=${arch:-$host}
        system=Darwin
        minimum=${MACOSX_DEPLOYMENT_TARGET:-$(sw_vers -productVersion | cut -d. -f1).0}
        target=$arch-apple-macos$minimum
        ;;
    iphoneos | iphonesimulator)
        sdk=$platform
        arch=arm64
        system=iOS
        minimum=${IPHONEOS_DEPLOYMENT_TARGET:-17.0}
        target=arm64-apple-ios$minimum
        [ "$sdk" = iphoneos ] || target+=-simulator
        ! has srt || { echo "ffmpeg.sh: SRT is built for a Mac only" >&2; exit 2; }
        ;;
    *) echo "$usage" >&2; exit 2 ;;
esac
root=$(xcrun --sdk "$sdk" --show-sdk-path)
tool() { xcrun --sdk "$sdk" --find "$1"; }
clang=$(tool clang)
jobs=$(sysctl -n hw.ncpu)
mkdir -p "$prefix/licenses"
prefix=$(cd "$prefix" && pwd)

fetch() {
    [ -f "$prefix/$1" ] || curl -sSLf --retry 3 --retry-all-errors -o "$prefix/$1" "$3"
    echo "$2  $prefix/$1" | shasum -a 256 -c - >/dev/null || {
        echo "ffmpeg.sh: $1 is not the release" >&2
        rm -f "$prefix/$1"
        exit 1
    }
    tar -xf "$prefix/$1" -C "$work"
}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
# What a static FFmpeg needs beside it, and a shared one has inside.
parts=$prefix
[ "$sdk" != macosx ] || parts=$work/parts
cmakes=(
    -DCMAKE_BUILD_TYPE=Release -DCMAKE_POLICY_VERSION_MINIMUM=3.5
    "-DCMAKE_SYSTEM_NAME=$system" "-DCMAKE_SYSTEM_PROCESSOR=$arch" "-DCMAKE_OSX_SYSROOT=$root"
    "-DCMAKE_OSX_ARCHITECTURES=$arch" "-DCMAKE_OSX_DEPLOYMENT_TARGET=$minimum"
    -DCMAKE_INSTALL_LIBDIR=lib
)

if has dav1d; then
    fetch "dav1d-$dav1d.tar.bz2" "$dav1d_sha256" \
        "https://code.videolan.org/videolan/dav1d/-/archive/$dav1d/dav1d-$dav1d.tar.bz2"
    family=$arch
    [ "$arch" != arm64 ] || family=aarch64
    cat >"$work/cross.txt" <<END
[binaries]
c = ['$clang', '-target', '$target', '-isysroot', '$root']
ar = '$(tool ar)'
strip = '$(tool strip)'
[host_machine]
system = 'darwin'
cpu_family = '$family'
cpu = '$family'
endian = 'little'
END
    (
        cd "$work/dav1d-$dav1d"
        meson setup build --cross-file "$work/cross.txt" --prefix "$parts" --libdir lib \
            --buildtype release --default-library static -Denable_tools=false -Denable_tests=false
        ninja -C build install
    )
    cp "$work/dav1d-$dav1d/COPYING" "$prefix/licenses/dav1d.txt"
fi
if has opus; then
    git init -q "$work/opus"
    git -C "$work/opus" fetch -q --depth 1 https://github.com/xiph/opus "$opus_commit"
    git -C "$work/opus" checkout -q FETCH_HEAD
    cmake -S "$work/opus" -B "$work/opus-build" "${cmakes[@]}" -DCMAKE_INSTALL_PREFIX="$parts" \
        "-DOPUS_PACKAGE_VERSION=$opus" -DBUILD_SHARED_LIBS=OFF -DOPUS_BUILD_PROGRAMS=OFF -DOPUS_BUILD_TESTING=OFF
    cmake --build "$work/opus-build" -j "$jobs"
    cmake --install "$work/opus-build"
    cp "$work/opus/COPYING" "$prefix/licenses/opus.txt"
fi
if has srt; then
    fetch "srt-$srt.tar.gz" "$srt_sha256" "https://github.com/Haivision/srt/archive/refs/tags/v$srt.tar.gz"
    patch -d "$work/srt-$srt" -p1 <"$here/srt.patch"
    cmake -S "$work/srt-$srt" -B "$work/srt-build" "${cmakes[@]}" -DCMAKE_INSTALL_PREFIX="$prefix" \
        -DCMAKE_INSTALL_NAME_DIR="$prefix/lib" -DCMAKE_SHARED_LINKER_FLAGS=-Wl,-headerpad_max_install_names \
        -DENABLE_APPS=OFF -DENABLE_STATIC=OFF -DUSE_ENCLIB=commoncrypto
    cmake --build "$work/srt-build" -j "$jobs"
    cmake --install "$work/srt-build"
    cp "$work/srt-$srt/LICENSE" "$prefix/licenses/srt.txt"
    cp "$here/srt.patch" "$prefix/licenses/"
    echo "$srt" >"$prefix/srt-version.txt"
fi

options=(
    --disable-autodetect
    --disable-debug
    --disable-doc
    --disable-programs
    --enable-pthreads
    --enable-audiotoolbox
    --enable-bzlib
    --enable-iconv
    --enable-securetransport
    --enable-videotoolbox
    --enable-zlib
    # Audible's old files, in a cipher Apple doesn't have.
    --disable-demuxer=aa
)
if [ "$sdk" = macosx ]; then
    options+=(--enable-shared --disable-static --enable-avfoundation)
else
    options+=(--enable-static --disable-shared --enable-pic)
fi
! has dav1d || options+=(--enable-libdav1d)
! has opus || options+=(--enable-libopus)
! has srt || options+=(--enable-libsrt)
options+=("$@")

cross=()
[ "$sdk/$arch" = "macosx/$host" ] || cross=(--enable-cross-compile)
fetch "ffmpeg-$version.tar.xz" "$sha256" "https://ffmpeg.org/releases/ffmpeg-$version.tar.xz"
cd "$work/ffmpeg-$version"
patch -p1 <"$here/ffmpeg.patch"
own="$parts/lib/pkgconfig:$prefix/lib/pkgconfig"
if [ "$sdk" = macosx ]; then
    export PKG_CONFIG_PATH="$own${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
else
    export PKG_CONFIG_LIBDIR="$own"
fi
flags="-target $target -isysroot $root"
./configure --prefix="$prefix" --pkg-config=pkg-config --pkg-config-flags=--static \
    --target-os=darwin --arch="$arch" ${cross[@]+"${cross[@]}"} \
    --cc="$clang" --host-cc=clang --ar="$(tool ar)" --ranlib="$(tool ranlib)" --nm="$(tool nm)" --strip="$(tool strip)" \
    --extra-cflags="$flags" --extra-libs=-liconv \
    --extra-ldflags="$flags -Wl,-headerpad_max_install_names" \
    "${options[@]}" || { tail -n 40 ffbuild/config.log >&2; exit 1; }
make -j"$jobs"
make install

if [ "$sdk/$arch" = "macosx/$host" ]; then
    "$clang" -isysroot "$root" -I"$prefix/include" "$here/tests/ciphers.c" -L"$prefix/lib" -lavutil \
        -Wl,-rpath,"$prefix/lib" -o "$work/ciphers"
    [ "$("$work/ciphers")" = "$ciphers" ] || {
        echo "ffmpeg.sh: the ciphers differ from FFmpeg's own" >&2
        exit 1
    }
fi

license=COPYING.LGPLv2.1
if grep -q '^#define CONFIG_GPL 1' config.h; then license=COPYING.GPLv2; fi
cp "$license" LICENSE.md "$here/ffmpeg.patch" "$prefix/licenses/"
printf '%s\n' "${options[@]}" >"$prefix/options.txt"
echo "$version" >"$prefix/version.txt"
