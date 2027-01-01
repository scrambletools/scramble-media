//! Scramble Tools' media engine, shared by plaa and foon: FFmpeg reads
//! and decodes files and streams of nearly any format, sound plays
//! through the system's output device, and pictures are handed to the
//! interface when the clock reaches them.

#[cfg(target_os = "android")]
pub mod android;
mod ass;
pub mod audio;
pub mod call;
#[cfg(target_os = "android")]
mod camera_android;
pub mod capture;
pub mod clock;
pub mod coded;
mod decode;
pub mod edit;
pub mod export;
mod ffi;
pub mod filter;
pub mod frame;
pub mod h264;
pub mod info;
#[cfg(target_os = "ios")]
mod input_ios;
mod inputs;
mod lanes;
mod layer;
#[cfg(target_os = "ios")]
mod listening_ios;
mod mix;
pub mod player;
#[cfg(target_os = "linux")]
pub mod pulse_cookie;
mod queue;
pub mod read;
pub mod record;
pub mod ring;
pub mod spectrum;
pub mod subtitle;
mod taken;
pub mod thumbnails;
mod trial;
pub mod waveform;
pub mod web;

pub use audio::{OutputDevice, output_devices};
pub use decode::{Picture, same_language};
pub use edit::{Clip, Edit, Feed, OWN, Other, Track, Transform};
pub use frame::{Matrix, VideoFrame};
pub use info::MediaInfo;
pub use player::{
    Event, LiveCodec, LiveItem, LivePicture, LivePictures, LivePull, LiveRaw, LiveSound, LiveVideo,
    LiveWake, Options, Player, Quality, Sampling, Source, Status,
};
pub use subtitle::SubtitlePicture;
pub use thumbnails::{Thumbnail, Thumbnails};

/// Sets FFmpeg up once: its network support, and only errors in its log.
pub fn init() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ = ffmpeg_next::init();
        ffmpeg_next::format::network::init();
        let level = if std::env::var_os("PLAA_FFMPEG_LOG").is_some() {
            ffmpeg_next::util::log::Level::Verbose
        } else {
            ffmpeg_next::util::log::Level::Error
        };
        ffmpeg_next::util::log::set_level(level);
    });
}

/// Whether this computer's short sleeps end about in time, as a test in
/// real time needs: a virtual Mac's last several times what was asked.
#[cfg(test)]
pub(crate) fn sleeps_in_time() -> bool {
    use std::time::{Duration, Instant};
    let asked = Duration::from_millis(5);
    let mut slept: Vec<Duration> = (0..21)
        .map(|_| {
            let start = Instant::now();
            std::thread::sleep(asked);
            start.elapsed()
        })
        .collect();
    slept.sort();
    let in_time = slept[10] < asked * 2;
    if !in_time {
        eprintln!("this computer's sleeps of {asked:?} last {:?}", slept[10]);
    }
    in_time
}

/// libass's version, such as "0.17.3", where it is there to draw ASS
/// subtitles, for `--version`.
pub fn libass_version() -> Option<String> {
    ass::version()
}

/// FFmpeg's version, such as "9.0.1", for Settings and `--version`.
pub fn ffmpeg_version() -> String {
    let release = ffi::version();
    release.strip_prefix('n').unwrap_or(&release).to_owned()
}
