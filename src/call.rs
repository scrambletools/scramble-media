//! What a call over the internet sends and hears: pictures coded as
//! H.264 and sound as Opus, ready for a WebRTC peer to carry, the
//! microphone's echo and noise taken out first, and the other side's
//! sound played through a jitter buffer.

mod cleaning;
mod hearing;
#[cfg(target_os = "android")]
mod mediacodec;
mod picture;
mod showing;
mod sizes;
mod sound;
mod speaking;

pub use cleaning::FarEnd;
pub use hearing::Hearing;
pub use picture::{
    Candidate, CodedPicture, FULL_SIZE, LEAST_BITS, MOST_SIZE, PictureCoder, candidates,
};
pub use showing::Showing;
pub(crate) use sizes::fit;
pub use sound::{CodedSound, SOUND_FRAME, SOUND_RATE, SoundCoder, SoundDecoder};
pub use speaking::{SOUND_BITS, Speaking};

/// Has an iPhone's sound go both ways, as [`Speaking`] does, without taking
/// it: for an app to call before CallKit gives it the sound.
#[cfg(target_os = "ios")]
pub fn ready_sound() -> Result<(), String> {
    crate::listening_ios::record(true)
}
