//! A call's microphone sound cleaned before it goes out: the other side's
//! voice, which the speaker plays and the microphone hears again, taken
//! out, then the room's steady noise, and the level evened, by WebRTC's
//! sound processing in Rust (sonora), 10 ms at a time.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use sonora::config::{
    AdaptiveDigital, EchoCanceller, GainController2, HighPassFilter, NoiseSuppression,
};
use sonora::{AudioProcessing, Config, StreamConfig};

use super::sound::{Resampler, SOUND_RATE};

/// What the processing takes at a time: 10 ms at 48 kHz.
const PIECE: usize = SOUND_RATE as usize / 100;

/// How long after the speaker is handed a sound its echo reaches the
/// processing, as a first guess: the echo canceller finds the true delay
/// itself.
const DELAY_GUESS_MS: i32 = 60;

/// What a call's speaker plays, kept for the microphone's echo canceller
/// to take: a second of it at most.
#[derive(Clone, Default)]
pub struct FarEnd(Arc<Mutex<Played>>);

#[derive(Default)]
struct Played {
    rate: u32,
    /// One channel, at `rate`.
    samples: VecDeque<f32>,
}

impl FarEnd {
    fn played_lock(&self) -> MutexGuard<'_, Played> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keeps `samples`, two channels interleaved at `rate`, as the output
    /// plays them.
    pub(crate) fn played(&self, samples: &[f32], rate: u32) {
        let mut played = self.played_lock();
        if played.rate != rate {
            played.samples.clear();
            played.rate = rate;
        }
        played.samples.extend(
            samples
                .as_chunks::<2>()
                .0
                .iter()
                .map(|[left, right]| (left + right) / 2.0),
        );
        let excess = played.samples.len().saturating_sub(rate as usize);
        played.samples.drain(..excess);
    }

    /// What was played since last taken, and its rate.
    fn take(&self) -> (u32, Vec<f32>) {
        let mut played = self.played_lock();
        let rate = played.rate;
        (rate, played.samples.drain(..).collect())
    }
}

/// The call's sound processing, cancelling the far end's echo when
/// asked.
fn processing(echo: bool) -> AudioProcessing {
    let config = Config {
        high_pass_filter: Some(HighPassFilter::default()),
        echo_canceller: echo.then(EchoCanceller::default),
        noise_suppression: Some(NoiseSuppression::default()),
        gain_controller2: Some(GainController2 {
            adaptive_digital: Some(AdaptiveDigital::default()),
            ..GainController2::default()
        }),
        ..Config::default()
    };
    let mono = StreamConfig::new(SOUND_RATE, 1);
    AudioProcessing::builder()
        .config(config)
        .capture_config(mono)
        .render_config(mono)
        .build()
}

/// Cleans the microphone's sound, mono at 48 kHz.
pub(crate) struct Cleaner {
    processing: AudioProcessing,
    far: Option<FarEnd>,
    /// The speaker's rate, and its sound brought to 48 kHz.
    far_rate: u32,
    far_resampler: Option<Resampler>,
    far_waiting: Vec<f32>,
    /// The microphone's sound short of a whole piece.
    near_waiting: Vec<f32>,
}

impl Cleaner {
    /// A cleaner taking the echo of what `far` plays out, where given.
    pub(crate) fn new(far: Option<FarEnd>) -> Self {
        Self {
            processing: processing(far.is_some()),
            far,
            far_rate: 0,
            far_resampler: None,
            far_waiting: Vec::new(),
            near_waiting: Vec::new(),
        }
    }

    /// How many samples wait for a whole piece.
    pub(crate) fn waiting(&self) -> usize {
        self.near_waiting.len()
    }

    /// Cleans `samples`, giving back the whole pieces there are: as many
    /// samples over time, less than 10 ms later.
    pub(crate) fn clean(&mut self, samples: &[f32]) -> Vec<f32> {
        self.near_waiting.extend_from_slice(samples);
        self.hear_far_end();
        let whole = self.near_waiting.len() / PIECE * PIECE;
        let mut cleaned = vec![0.0f32; whole];
        for (piece, out) in self.near_waiting[..whole]
            .as_chunks::<PIECE>()
            .0
            .iter()
            .zip(cleaned.as_chunks_mut::<PIECE>().0)
        {
            let _ = self.processing.set_stream_delay_ms(DELAY_GUESS_MS);
            if self
                .processing
                .process_capture_f32(&[piece], &mut [out])
                .is_err()
            {
                out.copy_from_slice(piece);
            }
            // A sample that's no number would leave the processing silent for good, so it starts anew.
            if !out.iter().all(|sample| sample.is_finite()) {
                self.processing = processing(self.far.is_some());
                out.fill(0.0);
            }
        }
        self.near_waiting.drain(..whole);
        cleaned
    }

    /// Hands the processing what the speaker played since last time.
    fn hear_far_end(&mut self) {
        let Some(far) = &self.far else {
            return;
        };
        let (rate, samples) = far.take();
        if rate == 0 || samples.is_empty() {
            return;
        }
        if rate != self.far_rate {
            self.far_rate = rate;
            self.far_resampler = Resampler::new(rate, SOUND_RATE).ok();
            self.far_waiting.clear();
        }
        let Some(resampled) = self
            .far_resampler
            .as_mut()
            .and_then(|resampler| resampler.run(&samples).ok())
        else {
            return;
        };
        self.far_waiting.extend(resampled);
        let whole = self.far_waiting.len() / PIECE * PIECE;
        let mut out = [0.0f32; PIECE];
        for piece in self.far_waiting[..whole].as_chunks::<PIECE>().0 {
            let _ = self
                .processing
                .process_render_f32(&[piece], &mut [&mut out[..]]);
        }
        self.far_waiting.drain(..whole);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Noise shaped a little like a voice: a random walk, so its power
    /// is mostly low, with words and gaps a quarter second each.
    fn voice(seconds: usize, seed: u64) -> Vec<f32> {
        let mut state = seed;
        let mut level = 0.0f32;
        (0..seconds * SOUND_RATE as usize)
            .map(|at| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                let step = ((state >> 40) as f32 / (1u64 << 24) as f32) - 0.5;
                level = (level * 0.95 + step * 0.3).clamp(-0.5, 0.5);
                let speaking = (at / (SOUND_RATE as usize / 4)).is_multiple_of(2);
                if speaking { level } else { 0.0 }
            })
            .collect()
    }

    fn power(samples: &[f32]) -> f32 {
        samples.iter().map(|sample| sample * sample).sum::<f32>() / samples.len().max(1) as f32
    }

    fn decibels(ratio: f32) -> f32 {
        10.0 * ratio.max(1e-12).log10()
    }

    /// The far end's voice, heard again by the microphone 40 ms later and
    /// half as loud, goes; the near end's own voice, when the far end is
    /// quiet, stays.
    #[test]
    fn the_echo_goes_and_the_voice_stays() {
        let far = FarEnd::default();
        let mut cleaner = Cleaner::new(Some(far.clone()));
        let far_voice = voice(8, 1);
        let near_voice = voice(2, 2);
        let delay = SOUND_RATE as usize / 25;
        let mut heard = Vec::new();
        let mut sent = Vec::new();
        // Eight seconds of the far end alone, then two of the near end alone.
        let total = far_voice.len() + near_voice.len();
        for start in (0..total).step_by(PIECE * 2) {
            let range = start..(start + PIECE * 2).min(total);
            let played: Vec<f32> = range
                .clone()
                .map(|at| far_voice.get(at).copied().unwrap_or(0.0))
                .collect();
            let stereo: Vec<f32> = played
                .iter()
                .flat_map(|sample| [*sample, *sample])
                .collect();
            far.played(&stereo, SOUND_RATE);
            let microphone: Vec<f32> = range
                .clone()
                .map(|at| {
                    let echo = at
                        .checked_sub(delay)
                        .and_then(|at| far_voice.get(at))
                        .map_or(0.0, |sample| sample * 0.5);
                    let near = at
                        .checked_sub(far_voice.len())
                        .and_then(|at| near_voice.get(at))
                        .copied()
                        .unwrap_or(0.0);
                    echo + near
                })
                .collect();
            heard.extend_from_slice(&microphone);
            sent.extend(cleaner.clean(&microphone));
        }
        let seconds = |from: usize, to: usize| from * SOUND_RATE as usize..to * SOUND_RATE as usize;
        let echo_left = decibels(power(&sent[seconds(5, 8)]) / power(&heard[seconds(5, 8)]));
        let voice_kept = decibels(power(&sent[seconds(9, 10)]) / power(&heard[seconds(9, 10)]));
        eprintln!("echo {echo_left:.1} dB, voice {voice_kept:.1} dB");
        assert!(echo_left < -20.0, "the echo is only {echo_left:.1} dB down");
        assert!(voice_kept > -6.0, "the voice is {voice_kept:.1} dB down");
    }

    /// Without a far end the sound only loses its noise and evens out:
    /// a voice keeps its length and most of its strength.
    #[test]
    fn without_a_far_end_the_voice_goes_through() {
        let mut cleaner = Cleaner::new(None);
        let near = voice(3, 3);
        let mut sent = Vec::new();
        for chunk in near.chunks(441) {
            sent.extend(cleaner.clean(chunk));
        }
        assert_eq!(sent.len() + cleaner.waiting(), near.len());
        let kept = decibels(
            power(&sent[SOUND_RATE as usize..]) / power(&near[SOUND_RATE as usize..sent.len()]),
        );
        assert!(kept > -6.0, "the voice is {kept:.1} dB down");
    }

    /// Sound that's no number, between silences as when a call moves
    /// between microphones, doesn't leave the cleaner silent: the voice
    /// after it goes through.
    #[test]
    #[cfg_attr(debug_assertions, ignore = "sonora stops a debug build on such sound")]
    fn the_voice_goes_through_after_sound_that_is_no_number() {
        let far = FarEnd::default();
        let mut cleaner = Cleaner::new(Some(far.clone()));
        let second = SOUND_RATE as usize;
        // The far end talks throughout, and the microphone hears it 40 ms later, a fifth as loud.
        let far_voice: Vec<f32> = voice(16, 5).iter().map(|sample| sample * 0.3).collect();
        let delay = second / 25;
        // A microphone that gives nothing, as one with none plugged in, and a second of no numbers.
        let near: Vec<f32> = voice(16, 4)
            .into_iter()
            .enumerate()
            .map(|(at, sample)| match at / second {
                5 => f32::NAN,
                4..10 => 0.0,
                _ => sample,
            })
            .collect();
        let mut sent = Vec::new();
        for start in (0..near.len()).step_by(2 * PIECE) {
            let range = start..start + 2 * PIECE;
            let played: Vec<f32> = far_voice[range.clone()]
                .iter()
                .flat_map(|sample| [*sample; 2])
                .collect();
            far.played(&played, SOUND_RATE);
            // The silent microphone hears no echo either.
            let heard: Vec<f32> = range
                .map(|at| match at / second {
                    4..10 => near[at],
                    _ => near[at] + at.checked_sub(delay).map_or(0.0, |at| far_voice[at] * 0.2),
                })
                .collect();
            sent.extend(cleaner.clean(&heard));
        }
        let from = 12 * second;
        let kept = decibels(power(&sent[from..]) / power(&near[from..sent.len()]));
        assert!(sent.iter().all(|sample| sample.is_finite()));
        // Without starting anew it would be no number, or silence.
        assert!(kept > -10.0, "the voice after is {kept:.1} dB down");
    }
}
