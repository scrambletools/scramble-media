//! iOS gives an app the microphone only while its audio session records as well as plays.

#![allow(unsafe_code)]

use std::sync::{Mutex, PoisonError};

use objc2_avf_audio::{
    AVAudioSession, AVAudioSessionCategoryOptions, AVAudioSessionCategoryPlayAndRecord,
    AVAudioSessionCategoryPlayback,
};

#[derive(Default)]
struct Open {
    recordings: usize,
    calls: usize,
}

static OPEN: Mutex<Open> = Mutex::new(Open {
    recordings: 0,
    calls: 0,
});

pub(crate) struct Listening {
    call: bool,
}

impl Listening {
    /// Call before the input device is asked for its format, which is none while the session only plays.
    pub(crate) fn start(call: bool) -> Result<Self, String> {
        let mut open = OPEN.lock().unwrap_or_else(PoisonError::into_inner);
        if open.calls == 0 && (call || open.recordings == 0) {
            record(call)?;
            // SAFETY: the app's one audio session.
            unsafe { AVAudioSession::sharedInstance().setActive_error(true) }
                .map_err(|error| error.localizedDescription().to_string())?;
        }
        *if call {
            &mut open.calls
        } else {
            &mut open.recordings
        } += 1;
        Ok(Self { call })
    }
}

impl Drop for Listening {
    fn drop(&mut self) {
        let mut open = OPEN.lock().unwrap_or_else(PoisonError::into_inner);
        *if self.call {
            &mut open.calls
        } else {
            &mut open.recordings
        } -= 1;
        let set = match *open {
            Open {
                recordings: 0,
                calls: 0,
            } => play(),
            Open { calls: 0, .. } if self.call => record(false),
            _ => return,
        };
        if let Err(error) = set {
            eprintln!("plaa: the audio session after recording: {error}");
        }
    }
}

/// Has the session record as well as play, for a call with a Bluetooth headset's microphone too.
pub(crate) fn record(call: bool) -> Result<(), String> {
    // Not the earpiece, where a call's sound goes.
    let mut options = AVAudioSessionCategoryOptions::DefaultToSpeaker
        | AVAudioSessionCategoryOptions::AllowBluetoothA2DP;
    if call {
        // A headset's microphone makes its sound that of a phone call, so a recording leaves it.
        options |= AVAudioSessionCategoryOptions::AllowBluetoothHFP;
    }
    // SAFETY: the app's one audio session, with a category and options that go together.
    unsafe {
        let category = AVAudioSessionCategoryPlayAndRecord.ok_or("iOS has no way to record")?;
        AVAudioSession::sharedInstance().setCategory_withOptions_error(category, options)
    }
    .map_err(|error| error.localizedDescription().to_string())
}

fn play() -> Result<(), String> {
    // SAFETY: as in `record`.
    unsafe {
        AVAudioSessionCategoryPlayback.map_or(Ok(()), |category| {
            AVAudioSession::sharedInstance().setCategory_error(category)
        })
    }
    .map_err(|error| error.localizedDescription().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_hears_a_headset_and_a_recording_does_not() {
        // SAFETY: the app's one audio session.
        let hears = || unsafe {
            AVAudioSession::sharedInstance()
                .categoryOptions()
                .contains(AVAudioSessionCategoryOptions::AllowBluetoothHFP)
        };
        let recording = Listening::start(false).expect("records");
        assert!(!hears());
        let call = Listening::start(true).expect("calls");
        assert!(hears());
        drop(Listening::start(false));
        assert!(hears());
        drop(call);
        assert!(!hears());
        drop(recording);
        // SAFETY: as above.
        let category = unsafe { AVAudioSession::sharedInstance().category() };
        // SAFETY: a constant of the system.
        assert_eq!(Some(&*category), unsafe { AVAudioSessionCategoryPlayback });
    }
}
