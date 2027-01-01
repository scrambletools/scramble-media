//! The sounds a call rings with, made here rather than read from files:
//! each tone plays a short tune, then a rest, over and over until it stops.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::audio::Output;
use crate::clock::Clock;

/// The chime's notes, in hertz, each this long, and the rest after them,
/// in seconds.
const NOTES: [f32; 4] = [1318.5, 1046.5, 1318.5, 1046.5];
const NOTE: f32 = 0.22;
const REST: f32 = 1.6;

/// How loud, at most, before the volume.
const LEVEL: f32 = 0.22;

/// How long a struck note fades out where it is cut off, so it ends
/// without a click.
const CUT_FADE: f32 = 0.02;

/// The tones a call can ring with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum Tone {
    /// Two soft notes, twice.
    #[default]
    Chime,
    /// Two bells struck fast, twice, as old telephones rang.
    Bell,
    /// Four rising wooden notes.
    Marimba,
    /// Three short beeps.
    Beeps,
    /// Two long, quiet notes.
    Soft,
}

impl Tone {
    /// Every tone, in the order a list shows them.
    pub const ALL: [Tone; 5] = [
        Tone::Chime,
        Tone::Bell,
        Tone::Marimba,
        Tone::Beeps,
        Tone::Soft,
    ];

    /// The tone's name in settings files.
    pub fn id(self) -> &'static str {
        match self {
            Tone::Chime => "chime",
            Tone::Bell => "bell",
            Tone::Marimba => "marimba",
            Tone::Beeps => "beeps",
            Tone::Soft => "soft",
        }
    }

    /// The tone named `id` in a settings file, if there is one.
    pub fn from_id(id: &str) -> Option<Tone> {
        Tone::ALL.into_iter().find(|tone| tone.id() == id.trim())
    }
}

/// A ring playing; dropping it stops it.
pub struct Ringer {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Ringer {
    /// Rings `tone` on output device `device`, by its id, or the system's
    /// default, at `volume` from 0 to 1, until dropped. Rings nowhere,
    /// quietly, where no device opens.
    pub fn start(device: Option<String>, volume: f32, tone: Tone) -> Ringer {
        Ringer::spawn(device, volume, tone, false)
    }

    /// Plays one round of `tone`, without its rest, as [`Ringer::start`]
    /// would ring it, so it can be heard before a call rings with it.
    pub fn once(device: Option<String>, volume: f32, tone: Tone) -> Ringer {
        Ringer::spawn(device, volume, tone, true)
    }

    fn spawn(device: Option<String>, volume: f32, tone: Tone, once: bool) -> Ringer {
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("plaa-ring".into())
                .spawn(move || ring(device.as_deref(), volume, tone, once, &stop))
                .ok()
        };
        Ringer { stop, thread }
    }
}

impl Drop for Ringer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            crate::audio::close_in_time(thread, "a ring");
        }
    }
}

fn ring(device: Option<&str>, volume: f32, tone: Tone, once: bool, stop: &AtomicBool) {
    // Paused until sound is queued, so a device that asks early cannot leave the ring waiting for good.
    let clock = Arc::new(Clock::new());
    let output = match Output::open(clock.clone(), volume, false, device) {
        Ok(output) => output,
        Err(error) => {
            eprintln!("plaa: no sound for the ring: {error}");
            return;
        }
    };
    let shared = output.shared.clone();
    let channels = usize::from(shared.channels.max(1));
    let mut cycle = pattern(tone, shared.rate, channels);
    if once {
        cycle.truncate(sounding(&cycle, channels));
    }
    let step = 1.0 / f64::from(shared.rate);
    // A tenth of a second at a time, so stopping is quick.
    let chunk = (shared.rate as usize / 10).max(1) * channels;
    let mut position = 0.0;
    loop {
        for piece in cycle.chunks(chunk) {
            if !shared.push(0, position, step, piece.to_vec(), stop) {
                return;
            }
            // Plays once sound is queued, and on again should the device ever run out.
            clock.set_paused(false);
            clock.end_wait();
            position += (piece.len() / channels) as f64 * step;
        }
        if once {
            break;
        }
    }
    // Plays out what is queued, and the device's own buffer after it,
    // before the output closes.
    let mut tail = 0;
    while !stop.load(Ordering::Relaxed) && tail < 8 {
        if shared.queued() == 0 {
            tail += 1;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// How many samples of `cycle` sound, up to the end of its last note.
fn sounding(cycle: &[f32], channels: usize) -> usize {
    let last = cycle
        .iter()
        .rposition(|sample| sample.abs() > LEVEL / 1000.0)
        .map_or(0, |at| at + 1);
    last.div_ceil(channels) * channels
}

/// One round of `tone`, `channels` to a frame at `rate`, each channel
/// alike, ending in its rest.
pub(crate) fn pattern(tone: Tone, rate: u32, channels: usize) -> Vec<f32> {
    let rate = rate.max(1) as f32;
    let mono = match tone {
        Tone::Chime => chime(rate),
        Tone::Bell => bell(rate),
        Tone::Marimba => marimba(rate),
        Tone::Beeps => beeps(rate),
        Tone::Soft => soft(rate),
    };
    let mut samples = Vec::with_capacity(mono.len() * channels);
    for value in mono {
        samples.extend(std::iter::repeat_n(value, channels));
    }
    samples
}

/// Each note a sine with a little of its octave, rising fast and fading
/// slowly.
fn chime(rate: f32) -> Vec<f32> {
    let note_frames = (NOTE * rate) as usize;
    let rest_frames = (REST * rate) as usize;
    let mut samples = Vec::with_capacity(note_frames * NOTES.len() + rest_frames);
    for hertz in NOTES {
        for frame in 0..note_frames {
            let time = frame as f32 / rate;
            let rise = (time / 0.005).min(1.0);
            let fade = (-time * 9.0).exp();
            let phase = std::f32::consts::TAU * hertz * time;
            let value = (phase.sin() + 0.25 * (2.0 * phase).sin()) * rise * fade * LEVEL / 1.25;
            samples.push(value);
        }
    }
    samples.extend(std::iter::repeat_n(0.0, rest_frames));
    samples
}

/// Two bells a major third apart, struck in turn twenty times a second,
/// for two bursts with a short gap, each strike ringing on as it fades.
fn bell(rate: f32) -> Vec<f32> {
    let mut onsets = Vec::new();
    for burst in [0.0, 0.6] {
        for strike in 0..8 {
            let hertz = if strike % 2 == 0 { 1000.0 } else { 1250.0 };
            onsets.push((burst + strike as f32 * 0.05, hertz));
        }
    }
    struck(rate, 3.0, &onsets, 0.6, |hertz, since| {
        let phase = std::f32::consts::TAU * hertz * since;
        ((phase.sin() + 0.5 * (2.32 * phase).sin()) * (-since / 0.12).exp()
            + 0.25 * (4.25 * phase).sin() * (-since / 0.04).exp())
            * (since / 0.002).min(1.0)
    })
}

/// C, E, G and the C above, each struck and fading, its bright overtone
/// gone first.
fn marimba(rate: f32) -> Vec<f32> {
    let onsets = [(0.0, 523.25), (0.15, 659.25), (0.3, 783.99), (0.45, 1046.5)];
    struck(rate, 2.4, &onsets, 0.8, |hertz, since| {
        let phase = std::f32::consts::TAU * hertz * since;
        (phase.sin() + 0.3 * (4.0 * phase).sin() * (-since * 30.0).exp())
            * (-since * 7.0).exp()
            * (since / 0.003).min(1.0)
    })
}

/// Three short, hollow beeps.
fn beeps(rate: f32) -> Vec<f32> {
    let onsets = [(0.0, 880.0), (0.16, 880.0), (0.32, 880.0)];
    struck(rate, 1.71, &onsets, 0.09, |hertz, since| {
        let phase = std::f32::consts::TAU * hertz * since;
        (phase.sin() + 0.2 * (3.0 * phase).sin()) * (since / 0.005).min(1.0)
    })
}

/// A and the E above, each swelling in slowly and dying away.
fn soft(rate: f32) -> Vec<f32> {
    let onsets = [(0.0, 440.0), (0.55, 659.25)];
    struck(rate, 3.2, &onsets, 1.6, |hertz, since| {
        let phase = std::f32::consts::TAU * hertz * since;
        let swell = (1.0 - (std::f32::consts::PI * (since / 0.12).min(1.0)).cos()) / 2.0;
        (phase.sin() + 0.15 * (2.0 * phase).sin()) * swell * (-since * 2.2).exp()
    })
}

/// `length` seconds of notes, each `(start, hertz)` in `onsets` sounding
/// `note(hertz, seconds since it started)` for at most `lasts` seconds,
/// added together and brought to [`LEVEL`] at their loudest.
fn struck(
    rate: f32,
    length: f32,
    onsets: &[(f32, f32)],
    lasts: f32,
    note: impl Fn(f32, f32) -> f32,
) -> Vec<f32> {
    let frames = (length * rate) as usize;
    let mut samples: Vec<f32> = (0..frames)
        .map(|frame| {
            let time = frame as f32 / rate;
            onsets
                .iter()
                .filter(|(start, _)| time >= *start && time - start < lasts)
                .map(|(start, hertz)| {
                    let since = time - start;
                    note(*hertz, since) * ((lasts - since) / CUT_FADE).min(1.0)
                })
                .sum()
        })
        .collect();
    let loudest = samples
        .iter()
        .fold(0.0f32, |most, sample| most.max(sample.abs()));
    if loudest > 0.0 {
        let gain = LEVEL / loudest;
        for sample in &mut samples {
            *sample *= gain;
        }
    }
    samples
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ring_is_quiet_enough_and_ends_in_silence() {
        let samples = pattern(Tone::Chime, 48_000, 2);
        let frames = samples.len() / 2;
        let expected = ((NOTE * 48_000.0) as usize) * NOTES.len() + (REST * 48_000.0) as usize;
        assert_eq!(frames, expected);
        for tone in Tone::ALL {
            let samples = pattern(tone, 48_000, 2);
            let seconds = samples.len() as f32 / 2.0 / 48_000.0;
            assert!((1.0..=4.0).contains(&seconds), "{tone:?} lasts {seconds} s");
            assert!(
                samples.iter().all(|sample| sample.abs() <= LEVEL + 1e-6),
                "{tone:?} too loud"
            );
            assert!(
                samples.iter().any(|sample| sample.abs() > LEVEL / 2.0),
                "{tone:?} too quiet"
            );
            // A rest of at least half a second after the tune.
            let rest = samples.len() - sounding(&samples, 2);
            assert!(rest >= 48_000, "{tone:?} rests {rest} samples");
            // Each channel alike.
            assert!(samples.chunks(2).all(|frame| frame[0] == frame[1]));
        }
    }

    #[test]
    fn struck_notes_end_without_a_click() {
        for tone in Tone::ALL {
            let samples = pattern(tone, 48_000, 1);
            let end = sounding(&samples, 1);
            // The last sounding samples are already near silence.
            let tail = &samples[end.saturating_sub(48)..end];
            assert!(
                tail.iter().all(|sample| sample.abs() < LEVEL / 4.0),
                "{tone:?} stops sharply"
            );
        }
    }

    #[test]
    fn tones_keep_their_names() {
        for tone in Tone::ALL {
            assert_eq!(Tone::from_id(tone.id()), Some(tone));
        }
        assert_eq!(Tone::from_id(" bell "), Some(Tone::Bell));
        assert_eq!(Tone::from_id("trumpet"), None);
        assert_eq!(Tone::default(), Tone::Chime);
    }
}
