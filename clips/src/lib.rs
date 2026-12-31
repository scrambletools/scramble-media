//! Records the camera, the microphone or an app's own pictures into a short clip, joins clips and plays them,
//! with the system's own codecs. On Linux it runs the `ffmpeg` program the person has installed.

mod frames;
mod studio;
#[cfg_attr(target_os = "android", path = "android/mod.rs")]
#[cfg_attr(any(target_os = "ios", target_os = "macos"), path = "apple/mod.rs")]
#[cfg_attr(target_os = "linux", path = "linux/mod.rs")]
#[cfg_attr(windows, path = "windows/mod.rs")]
#[cfg_attr(
    not(any(
        target_os = "android",
        target_os = "ios",
        target_os = "linux",
        target_os = "macos",
        windows
    )),
    path = "none.rs"
)]
mod system;
#[cfg(any(target_os = "android", test))]
mod yuv;

use std::fmt;
use std::time::Duration;

#[cfg(target_os = "android")]
pub mod android {
    pub use crate::system::set_java;
}
pub use frames::Camera;
pub(crate) use frames::{Frames, fitted};
pub use studio::{Pictures, Studio, clip_details, join_clips, video_fits};

/// Red, green, blue and opacity for each pixel, in rows from the top.
#[derive(Clone, Debug, PartialEq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Details {
    pub seconds: f32,
    /// None are known of a clip at an address.
    pub bytes: u64,
    pub has_pictures: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    /// A recording ends by itself after this long.
    pub longest: Option<Duration>,
    /// The longer side of the camera's pictures.
    pub side: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            longest: None,
            side: 1280,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The person, or the system's settings, said no.
    Denied,
    /// This device can't do it, or lacks a program for it.
    Unavailable,
    /// Clips to join are not all of one size, or only some have sound.
    Different,
    Failed(String),
}

impl fmt::Display for Error {
    fn fmt(&self, to: &mut fmt::Formatter<'_>) -> fmt::Result {
        to.write_str(match self {
            Self::Denied => "not allowed",
            Self::Unavailable => "not available on this device",
            Self::Different => "the clips differ in size or sound",
            Self::Failed(why) => why,
        })
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

pub(crate) fn failed(why: impl fmt::Display) -> Error {
    Error::Failed(why.to_string())
}

pub(crate) fn bit_rate((width, height): (u32, u32)) -> u32 {
    (width * height * 4).clamp(2_000_000, 40_000_000)
}

/// The largest pictures the camera gives, found without turning it on or asking the person.
pub fn camera_size(front: bool) -> Option<(u32, u32)> {
    std::thread::spawn(move || system::camera_size(front))
        .join()
        .ok()
        .flatten()
}
