# scramble-media

Scramble Tools' media engine for Rust, shared by
[plaa](https://github.com/scrambletools/plaa) and
[foon](https://github.com/scrambletools/foon). FFmpeg reads and decodes
files, streams and cameras, on the graphics card where it can; sound
plays through the system's output device by cpal; and pictures reach the
interface when the playback clock gets to them. It also records the
screen and cameras, exports edits, and makes thumbnails and waveforms.

For calls over the internet, its `call` module codes a camera's pictures
as H.264 on the graphics card (NVENC, VA-API, AMF, Quick Sync, Media
Foundation or VideoToolbox), by the phone's encoder on Android, or by
Cisco's OpenH264, and a microphone's sound as Opus, its echo and noise taken out by
[sonora](https://crates.io/crates/sonora), WebRTC's sound processing in
Rust. It plays the other side's sound through a jitter buffer.

A call's pictures stay upright as the phone turns: an iPhone says so itself,
and an Android app tells `android::set_display_rotation`. On an iPhone
`Speaking` also hears a Bluetooth headset, which a recording leaves to
music. An app that shows its calls with CallKit calls `call::ready_sound`
before CallKit gives it the sound. `Camera::is_front` tells which camera
faces the person.

A call sends 720p at most. One started with `Showing::start_up_to`, or told
`set_most` in mid-call, sends up to the size it is given, `call::FULL_SIZE`
for the camera's own, which is 4K at most. The camera then opens at the
size that takes, at about 30 pictures a second. The pictures get smaller
while the bits a second are too few (4K takes 10 Mbit/s, 1440p 5, 1080p 2.5,
720p 1), where the encoder refuses a size, and where the computer doesn't
keep up. `Showing::size` says what goes out. On Android the phone's own
decoder takes over for a call's pictures larger than 720p.

It grew up inside plaa as `plaa-media`, and its history came with it.

## Showing pictures

`scramble-media-view`, in `view`, is an [iced](https://iced.rs) widget that
draws a player's pictures. Each window keeps a `Screen`, which holds how far
the picture is zoomed in.

```rust
Video::new(&self.player, &self.screen)
    .transform(self.edit.transform)
    .hide_cursor(self.is_idle)
    .on_zoom(Message::Zoomed)
```

`Message::Zoomed` hands its change to `Screen::change`. The wheel zooms with
the command key held, and one finger or the mouse moves the zoomed picture.
For two fingers, put it in `scramble_ui::pinch::area` and hand each step to
`Screen::pinch`. `on_move` hears of the pointer, to bring hidden controls
back.

`cargo run --release -p scramble-media-view --example video -- <file>` tries
it.

## Recording clips

`scramble-media-clips`, in `clips`, records the camera, the microphone or an
app's own pictures into a short MP4 or M4A file, joins clips without coding
them again, and plays them. It uses the system's own codecs and none of the
FFmpeg libraries, so an app can take it alone. On Linux it runs the `ffmpeg`
program the person has installed.

```rust
let mut studio = Studio::new(Settings { longest: Some(Duration::from_secs(60)), ..Settings::default() });
studio.film(true, &file)?;
let pictures = studio.pictures();
studio.finish()?;
```

`draw` and `add` record pictures an app makes itself, of a size that
`video_fits` allows. The app asks for the camera and the microphone first,
and declares them where its system wants that.

`Camera` shows the camera without recording it. On Android it is off while
the app is off the screen, and comes back by itself, also after another app
has used the camera.

`is_recording` says whether there is something to `finish`. On Android and
Linux a recording ends by itself when the camera is unplugged or another app
takes it, and on Android also when the app leaves the screen without a
foreground service. `finish` still keeps what there is. A headset may come
and go while the microphone records. On an iPhone, other apps are told that
they may play again once a recording with the microphone is over.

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

For Android, `android/ffmpeg.sh arm64-v8a <folder>` (or `x86_64`) builds an
LGPL FFmpeg with OpenSSL and dav1d, and puts their licenses beside it. An
app with calls adds `opus` at the end, for their sound, which takes CMake too.
It needs `ANDROID_NDK_HOME`, meson, ninja and pkg-config. Set `FFMPEG_DIR` to
the folder and build with scramble-ui's `android/cargo.sh`, then ship the
libraries in the folder's `lib` with the app. Call `android::set_java`
before anything else here;
[scramble-ui's guide](https://github.com/scrambletools/scramble-ui/blob/main/docs/ANDROID.md)
says how.

For an App Store build on a Mac, and for an iPhone or iPad,
`apple/ffmpeg.sh macos <folder> dav1d opus srt` (or `macos-x86_64`,
`iphoneos`, `iphonesimulator`) builds an LGPL FFmpeg whose encryption is all
Apple's, so the app needs no French encryption declaration for it. `dav1d`,
`opus` and `srt` are each up to the app; SRT is for a Mac only. Options for
FFmpeg's own configure come after `--`, such as `-- --enable-gpl
--enable-libx264` for a download outside the App Store, and libraries they
name come from Homebrew. It is shared on a Mac and static on a phone, for the
system in `MACOSX_DEPLOYMENT_TARGET` or `IPHONEOS_DEPLOYMENT_TARGET`. It
needs cmake, meson, ninja and pkgconf, and nasm for an Intel Mac. Ship what
it puts in `licenses`, which has the patches too, and run
`apple/check-encryption.sh <app>` on the finished app: it fails when a
cipher of the app's own is left. That FFmpeg speaks TLS 1.2 at most. Audible's `.aa` files and password-protected
TTA and HCA sound don't play on it, because their ciphers aren't Apple's.

ASS subtitles are drawn by libass when the system has it; the crate
loads it as it runs, so building needs nothing more. OpenH264 is loaded
the same way, from a path the app gives: Cisco's own build, which the
person downloads from Cisco, as its license asks. The crate checks the
file against the hashes of Cisco's releases before loading it.

## Trying it

`cargo run --release --example play -- <file>` plays a file without a
window and says what it showed, and `--example camera -- --list` lists
the cameras FFmpeg finds. `--example call_echo` plays the microphone
back a moment later as a call would, to hear the echo canceller at work
(`--no-cleaning` turns it off). The other examples export, record the
screen, make thumbnails and scrub through a file.

`PLAA_FFMPEG_LOG=1` shows FFmpeg's own messages, and `PLAA_TEST_CAMERA=1`
offers FFmpeg's test picture as the first camera. Both keep their plaa
names for now.

`cargo test` codes pictures with each encoder this computer has, and
`OPENH264_LIBRARY=<path>` adds Cisco's OpenH264 from that file. The test
that opens the default microphone runs only when asked for, with
`cargo test -- --ignored`.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option. FFmpeg keeps its own license,
LGPL or GPL as it was built; an app that bundles FFmpeg follows its
terms. `apple/ffmpeg.patch` is under the LGPL, version 2.1 or later, as FFmpeg
is, and `apple/srt.patch` under the MPL 2.0, as SRT is.
