//! This side's sound in a call: the microphone's, mixed to one channel,
//! resampled to 48 kHz and coded as Opus, each frame handed on as it is
//! coded, timed from when the call began.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::cleaning::{Cleaner, FarEnd};
use super::sound::{CALL_PERIOD, CodedSound, Resampler, SOUND_RATE, SoundCoder, sample_time};
use crate::record::{Microphone, SoundTap, sound_time};

/// The bits a second a call's sound is coded at: speech, clearly.
pub const SOUND_BITS: u32 = 32_000;

/// How long the coding thread waits for sound before looking whether to
/// stop.
const TAKE_WAIT: Duration = Duration::from_millis(50);

/// The microphone's sound going out; dropping it closes the microphone.
pub struct Speaking {
    microphone: Microphone,
    muted: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Speaking {
    /// Opens input device `device`, by its id, or the system's default,
    /// and hands `send` each frame coded, timed from `start`, its noise
    /// taken out, and the echo of what `far` plays, which
    /// [`Hearing::far_end`](super::Hearing::far_end) gives.
    pub fn start(
        device: Option<&str>,
        start: Instant,
        (muted, far): (bool, Option<FarEnd>),
        send: impl FnMut(CodedSound) + Send + 'static,
    ) -> Result<Self, String> {
        let microphone = Microphone::open_in_periods(device, CALL_PERIOD)?;
        let tap = microphone.tap();
        let muted = Arc::new(AtomicBool::new(muted));
        let stop = Arc::new(AtomicBool::new(false));
        let mut coder = SoundCoder::new(SOUND_BITS)?;
        let mut resampler = Resampler::new(tap.format().0, SOUND_RATE)?;
        let mut cleaner = Cleaner::new(far);
        let thread = {
            let (muted, stop) = (muted.clone(), stop.clone());
            std::thread::Builder::new()
                .name("scramble-call-microphone".into())
                .spawn(move || {
                    if let Err(error) = speak(
                        &tap,
                        start,
                        (&mut coder, &mut resampler, &mut cleaner),
                        (&muted, &stop),
                        send,
                    ) {
                        eprintln!("scramble-media: the call's microphone stopped: {error}");
                    }
                    tap.end();
                })
                .map_err(|error| error.to_string())?
        };
        Ok(Self {
            microphone,
            muted,
            stop,
            thread: Some(thread),
        })
    }

    /// Sends silence in place of the sound, or the sound again.
    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    /// The microphone, for its name, gain and levels.
    pub fn microphone(&self) -> &Microphone {
        &self.microphone
    }
}

impl Drop for Speaking {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn speak(
    tap: &SoundTap,
    start: Instant,
    (coder, resampler, cleaner): (&mut SoundCoder, &mut Resampler, &mut Cleaner),
    (muted, stop): (&AtomicBool, &AtomicBool),
    mut send: impl FnMut(CodedSound),
) -> Result<(), String> {
    let (rate, channels) = tap.format();
    let channels = usize::from(channels.max(1));
    tap.start();
    // Frames taken so far, at the device's rate, from `start`.
    let mut counted = 0i64;
    while !stop.load(Ordering::Relaxed) {
        let samples = tap.take(TAKE_WAIT);
        let frames = samples.len() / channels;
        if frames == 0 {
            continue;
        }
        let begins = sound_time(counted, frames, rate, start);
        counted = begins + frames as i64;
        let mono: Vec<f32> = if muted.load(Ordering::Relaxed) {
            vec![0.0; frames]
        } else {
            samples
                .chunks_exact(channels)
                .map(|frame| frame.iter().sum::<f32>() / channels as f32)
                .collect()
        };
        // The cleaner hands back sound that waited in it first.
        let time = Duration::from_secs_f64(begins.max(0) as f64 / f64::from(rate.max(1)))
            .saturating_sub(sample_time(cleaner.waiting()));
        let cleaned = cleaner.clean(&resampler.run(&mono)?);
        for coded in coder.code(&cleaned, time)? {
            send(coded);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// The default microphone's sound goes out as Opus frames 20 ms
    /// apart. Opens the microphone, so it runs only when asked for.
    #[test]
    #[ignore = "opens the microphone"]
    fn the_microphone_goes_out_coded() {
        let coded = Arc::new(Mutex::new(Vec::<CodedSound>::new()));
        let start = Instant::now();
        let speaking = {
            let coded = coded.clone();
            Speaking::start(None, start, (false, None), move |frame| {
                coded.lock().unwrap().push(frame);
            })
            .unwrap()
        };
        eprintln!("{}", speaking.microphone().name());
        std::thread::sleep(Duration::from_secs(1));
        speaking.set_muted(true);
        std::thread::sleep(Duration::from_millis(500));
        drop(speaking);
        let coded = coded.lock().unwrap();
        eprintln!(
            "{} frames, from {:?} to {:?}",
            coded.len(),
            coded.first().map(|frame| frame.time),
            coded.last().map(|frame| frame.time)
        );
        assert!((60..=80).contains(&coded.len()), "{} frames", coded.len());
        for pair in coded.windows(2) {
            assert_eq!(pair[1].time - pair[0].time, Duration::from_millis(20));
        }
    }
}
