//! iOS gives an app the microphone only while its audio session says it
//! records as well as plays. plaa says so while a microphone is open, and
//! goes back to playing alone after, so that sound keeps its full quality
//! over Bluetooth and iOS shows no recording that is not going on.

#![allow(unsafe_code)]

use std::sync::{Mutex, PoisonError};

use objc2_avf_audio::{
    AVAudioSession, AVAudioSessionCategoryOptions, AVAudioSessionCategoryPlayAndRecord,
    AVAudioSessionCategoryPlayback,
};

/// How many microphones are open.
static OPEN: Mutex<usize> = Mutex::new(0);

/// The audio session, recording until the last of these is dropped.
pub(crate) struct Listening(());

impl Listening {
    /// Call before the input device is asked for its format, which is
    /// none while the session only plays.
    pub(crate) fn start() -> Result<Self, String> {
        let mut open = OPEN.lock().unwrap_or_else(PoisonError::into_inner);
        if *open == 0 {
            // SAFETY: the app's one audio session, with a category and
            // options that go together.
            unsafe {
                let category =
                    AVAudioSessionCategoryPlayAndRecord.ok_or("iOS has no way to record")?;
                let session = AVAudioSession::sharedInstance();
                session
                    .setCategory_withOptions_error(
                        category,
                        // Not the earpiece, where a call's sound goes.
                        AVAudioSessionCategoryOptions::DefaultToSpeaker
                            | AVAudioSessionCategoryOptions::AllowBluetoothA2DP,
                    )
                    .and_then(|()| session.setActive_error(true))
                    .map_err(|error| error.localizedDescription().to_string())?;
            }
        }
        *open += 1;
        Ok(Self(()))
    }
}

impl Drop for Listening {
    fn drop(&mut self) {
        let mut open = OPEN.lock().unwrap_or_else(PoisonError::into_inner);
        *open -= 1;
        if *open == 0 {
            // SAFETY: as in `start`.
            let set = unsafe {
                AVAudioSessionCategoryPlayback.map_or(Ok(()), |category| {
                    AVAudioSession::sharedInstance().setCategory_error(category)
                })
            };
            if let Err(error) = set {
                eprintln!("plaa: the audio session after recording: {error}");
            }
        }
    }
}
