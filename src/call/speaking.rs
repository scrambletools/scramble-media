//! This side's sound in a call: the microphone's, mixed to one channel,
//! resampled to 48 kHz and coded as Opus, each frame handed on as it is
//! coded, timed from when the call began.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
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

/// How soon after a microphone was opened in place of a lost one, or
/// tried, another may be.
const REOPEN_EVERY: Duration = Duration::from_secs(1);

/// The microphone's sound going out; dropping it closes the microphone.
pub struct Speaking {
    /// The microphone, which the coding thread opens again when it's lost.
    microphone: Arc<Mutex<Microphone>>,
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
        let microphone = Arc::new(Mutex::new(Microphone::open_in_periods(
            device,
            CALL_PERIOD,
        )?));
        let muted = Arc::new(AtomicBool::new(muted));
        let stop = Arc::new(AtomicBool::new(false));
        let mut coder = SoundCoder::new(SOUND_BITS)?;
        let mut cleaner = Cleaner::new(far);
        let thread = {
            let (microphone, muted, stop) = (microphone.clone(), muted.clone(), stop.clone());
            let device = device.map(str::to_owned);
            std::thread::Builder::new()
                .name("scramble-call-microphone".into())
                .spawn(move || {
                    if let Err(error) = speak(
                        (&microphone, device.as_deref()),
                        start,
                        (&mut coder, &mut cleaner),
                        (&muted, &stop),
                        send,
                    ) {
                        eprintln!("scramble-media: the call's microphone stopped: {error}");
                    }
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

    /// The microphone, for its name, gain and levels; another one once
    /// it was lost and opened again.
    pub fn microphone(&self) -> MutexGuard<'_, Microphone> {
        held(&self.microphone)
    }
}

fn held(microphone: &Mutex<Microphone>) -> MutexGuard<'_, Microphone> {
    microphone.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Drop for Speaking {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The sound of the microphone in use, as taken from it.
struct Taking {
    tap: SoundTap,
    rate: u32,
    channels: usize,
    resampler: Resampler,
}

impl Taking {
    fn from(microphone: &Mutex<Microphone>) -> Result<Self, String> {
        let tap = held(microphone).tap();
        let (rate, channels) = tap.format();
        tap.start();
        Ok(Self {
            tap,
            rate,
            channels: usize::from(channels.max(1)),
            resampler: Resampler::new(rate, SOUND_RATE)?,
        })
    }
}

impl Drop for Taking {
    fn drop(&mut self) {
        self.tap.end();
    }
}

/// Opening microphones in place of lost ones: when it was last tried,
/// and whether that failed.
#[derive(Default)]
struct Reopening {
    tried: Option<Instant>,
    failing: bool,
}

/// Opens input device `device`, or the system's default, in place of a
/// lost microphone, unless that was tried in the last `REOPEN_EVERY`:
/// whether it opened.
fn reopen(
    (microphone, device): (&Mutex<Microphone>, Option<&str>),
    reopening: &mut Reopening,
) -> bool {
    if reopening
        .tried
        .is_some_and(|tried| tried.elapsed() < REOPEN_EVERY)
    {
        return false;
    }
    reopening.tried = Some(Instant::now());
    match Microphone::open_in_periods(device, CALL_PERIOD) {
        Ok(opened) => {
            eprintln!(
                "scramble-media: the call's microphone was lost, and {} opened in its place",
                opened.name()
            );
            let lost = {
                let mut microphone = held(microphone);
                opened.set_like(&microphone);
                std::mem::replace(&mut *microphone, opened)
            };
            // Closed outside the lock.
            drop(lost);
            reopening.failing = false;
            true
        }
        Err(error) => {
            if !std::mem::replace(&mut reopening.failing, true) {
                eprintln!(
                    "scramble-media: the call's microphone was lost, and won't open again yet: {error}"
                );
            }
            false
        }
    }
}

fn speak(
    (microphone, device): (&Mutex<Microphone>, Option<&str>),
    start: Instant,
    (coder, cleaner): (&mut SoundCoder, &mut Cleaner),
    (muted, stop): (&AtomicBool, &AtomicBool),
    mut send: impl FnMut(CodedSound),
) -> Result<(), String> {
    let mut taking = Taking::from(microphone)?;
    // Frames taken so far, at the device's rate, from `start`.
    let mut counted = 0i64;
    let mut reopening = Reopening::default();
    while !stop.load(Ordering::Relaxed) {
        if taking.tap.lost() {
            if reopen((microphone, device), &mut reopening) {
                taking = Taking::from(microphone)?;
                // The new device's sound is timed from now, after the gap.
                counted = (start.elapsed().as_secs_f64() * f64::from(taking.rate)) as i64;
            } else {
                std::thread::sleep(TAKE_WAIT);
            }
            continue;
        }
        let Taking {
            tap,
            rate,
            channels,
            resampler,
        } = &mut taking;
        let (rate, channels) = (*rate, *channels);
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

    /// A microphone lost partway through is opened again, and its sound
    /// goes on after a short gap. Opens input device
    /// `SCRAMBLE_MEDIA_MICROPHONE`, by its id, or the default one, so it
    /// runs only when asked for.
    #[test]
    #[ignore = "opens a microphone"]
    fn a_lost_microphone_is_opened_again() {
        let device = std::env::var("SCRAMBLE_MEDIA_MICROPHONE").ok();
        // A device not there would open the default in its place.
        if let Some(device) = &device {
            let listed = crate::record::input_devices();
            assert!(
                listed.iter().any(|listed| &listed.id == device),
                "{device} isn't among {listed:?}"
            );
        }
        let coded = Arc::new(Mutex::new(Vec::<CodedSound>::new()));
        let start = Instant::now();
        let speaking = {
            let coded = coded.clone();
            Speaking::start(device.as_deref(), start, (false, None), move |frame| {
                coded.lock().unwrap().push(frame);
            })
            .unwrap()
        };
        speaking.microphone().set_gain(6.0);
        std::thread::sleep(Duration::from_millis(500));
        speaking.microphone().tap().lose();
        std::thread::sleep(Duration::from_secs(1));
        let reopened = !speaking.microphone().tap().lost();
        let gain = speaking.microphone().gain();
        eprintln!("{}", speaking.microphone().name());
        drop(speaking);
        assert!(reopened, "another microphone opened");
        assert!((gain - 2.0).abs() < 0.01, "the gain went over, {gain}");
        let coded = coded.lock().unwrap();
        let gaps: Vec<_> = coded
            .windows(2)
            .map(|pair| pair[1].time - pair[0].time)
            .filter(|gap| *gap != Duration::from_millis(20))
            .collect();
        eprintln!(
            "{} frames, from {:?} to {:?}, gaps {gaps:?}",
            coded.len(),
            coded.first().map(|frame| frame.time),
            coded.last().map(|frame| frame.time)
        );
        assert!((60..=80).contains(&coded.len()), "{} frames", coded.len());
        assert!(gaps.len() <= 1, "{gaps:?}");
        assert!(gaps.iter().all(|gap| *gap < Duration::from_millis(300)));
        let last = coded.last().unwrap().time;
        assert!(last > Duration::from_millis(1350), "the last at {last:?}");
    }
}
