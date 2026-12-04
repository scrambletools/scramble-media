//! The sound a call rings with, made here rather than read from a file:
//! two soft notes, twice, then a rest, over and over until it stops.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use crate::audio::Output;
use crate::clock::Clock;

/// The notes, in hertz, each this long, and the rest after them, in
/// seconds.
const NOTES: [f32; 4] = [1318.5, 1046.5, 1318.5, 1046.5];
const NOTE: f32 = 0.22;
const REST: f32 = 1.6;

/// How loud, at most, before the volume.
const LEVEL: f32 = 0.22;

/// A ring playing; dropping it stops it.
pub struct Ringer {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Ringer {
    /// Rings on output device `device`, by its id, or the system's
    /// default, at `volume` from 0 to 1. Rings nowhere, quietly, where no
    /// device opens.
    pub fn start(device: Option<String>, volume: f32) -> Ringer {
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("plaa-ring".into())
                .spawn(move || ring(device.as_deref(), volume, &stop))
                .ok()
        };
        Ringer { stop, thread }
    }
}

impl Drop for Ringer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn ring(device: Option<&str>, volume: f32, stop: &AtomicBool) {
    let clock = Arc::new(Clock::new());
    clock.set_paused(false);
    let output = match Output::open(clock, volume, false, device) {
        Ok(output) => output,
        Err(error) => {
            eprintln!("plaa: no sound for the ring: {error}");
            return;
        }
    };
    let shared = output.shared.clone();
    let cycle = pattern(shared.rate, usize::from(shared.channels));
    let step = 1.0 / f64::from(shared.rate);
    let channels = usize::from(shared.channels.max(1));
    // A tenth of a second at a time, so stopping is quick.
    let chunk = (shared.rate as usize / 10).max(1) * channels;
    let mut position = 0.0;
    while !stop.load(Ordering::Relaxed) {
        for piece in cycle.chunks(chunk) {
            if !shared.push(0, position, step, piece.to_vec(), stop) {
                return;
            }
            position += (piece.len() / channels) as f64 * step;
        }
    }
}

/// One round of the ring, `channels` to a frame at `rate`: each note a
/// sine with a little of its octave, rising fast and fading slowly.
pub(crate) fn pattern(rate: u32, channels: usize) -> Vec<f32> {
    let rate = rate.max(1) as f32;
    let note_frames = (NOTE * rate) as usize;
    let rest_frames = (REST * rate) as usize;
    let mut samples = Vec::with_capacity((note_frames * NOTES.len() + rest_frames) * channels);
    for hertz in NOTES {
        for frame in 0..note_frames {
            let time = frame as f32 / rate;
            let rise = (time / 0.005).min(1.0);
            let fade = (-time * 9.0).exp();
            let phase = std::f32::consts::TAU * hertz * time;
            let value = (phase.sin() + 0.25 * (2.0 * phase).sin()) * rise * fade * LEVEL / 1.25;
            samples.extend(std::iter::repeat_n(value, channels));
        }
    }
    samples.extend(std::iter::repeat_n(0.0, rest_frames * channels));
    samples
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ring_is_quiet_enough_and_ends_in_silence() {
        let samples = pattern(48_000, 2);
        let frames = samples.len() / 2;
        let expected = ((NOTE * 48_000.0) as usize) * NOTES.len() + (REST * 48_000.0) as usize;
        assert_eq!(frames, expected);
        assert!(samples.iter().all(|sample| sample.abs() <= LEVEL));
        assert!(samples.iter().any(|sample| sample.abs() > LEVEL / 2.0));
        assert!(
            samples[samples.len() - 2..]
                .iter()
                .all(|sample| *sample == 0.0)
        );
        // Each channel alike.
        assert!(samples.chunks(2).all(|frame| frame[0] == frame[1]));
    }
}
