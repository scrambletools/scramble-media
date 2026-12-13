# scramble-media

Scramble Tools' media engine for Rust, shared by
[plaa](https://github.com/scrambletools/plaa) and
[foon](https://github.com/scrambletools/foon). FFmpeg reads and decodes
files, streams and cameras, on the graphics card where it can; sound
plays through the system's output device by cpal; and pictures reach the
interface when the playback clock gets to them. It also records the
screen and cameras, exports edits, and makes thumbnails and waveforms.

It grew up inside plaa as `plaa-media`, and its history came with it.

## Building

It builds with Rust 1.95 or newer and FFmpeg's development files.

```sh
# Arch
sudo pacman -S clang pkgconf ffmpeg alsa-lib pipewire
# Debian and Ubuntu
sudo apt install clang libclang-dev pkg-config libasound2-dev libpipewire-0.3-dev \
  libavcodec-dev libavdevice-dev libavformat-dev libavutil-dev libavfilter-dev \
  libswscale-dev libswresample-dev
# Fedora (FFmpeg from RPM Fusion)
sudo dnf install clang pkgconf alsa-lib-devel pipewire-devel ffmpeg-devel
```

On macOS, install the Xcode Command Line Tools and `brew install ffmpeg
pkgconf`, and set `LIBCLANG_PATH` to their `usr/lib` folder
(`/Library/Developer/CommandLineTools/usr/lib`) when Xcode itself is not
installed. On Windows, install the Visual Studio C++ build tools and LLVM,
set `LIBCLANG_PATH` to LLVM's `bin` folder, unpack a shared FFmpeg build
(such as [BtbN's](https://github.com/BtbN/FFmpeg-Builds/releases)) and
set `FFMPEG_DIR` to it, with its `bin` folder on the `PATH`.

ASS subtitles are drawn by libass when the system has it; the crate
loads it as it runs, so building needs nothing more.

## Trying it

`cargo run --release --example play -- <file>` plays a file without a
window and says what it showed, and `--example camera -- --list` lists
the cameras FFmpeg finds. The other examples export, record the screen,
make thumbnails and scrub through a file.

`PLAA_FFMPEG_LOG=1` shows FFmpeg's own messages, and `PLAA_TEST_CAMERA=1`
offers FFmpeg's test picture as the first camera. Both keep their plaa
names for now.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option. FFmpeg keeps its own license,
LGPL or GPL as it was built; an app that bundles FFmpeg follows its
terms.
