//! The other side's sound in a call, played as it comes. Its Opus frames
//! wait in a jitter buffer just long enough to even out how unevenly the
//! network brings them, and play in order; a frame that never comes is
//! covered by the one before it, played backwards as it fades.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::cleaning::FarEnd;
use super::sound::{CALL_PERIOD, Resampler, SOUND_FRAME, SOUND_RATE, SoundDecoder};
use crate::audio::{Output, SoundCopy};
use crate::clock::Clock;

/// How long each frame lasts.
const FRAME: Duration = Duration::from_millis(20);

/// The least and most the jitter buffer waits, and how many times the
/// network's jitter it waits beyond a frame.
const LEAST_WAIT: Duration = Duration::from_millis(20);
const MOST_WAIT: Duration = Duration::from_millis(400);
const JITTER_TIMES: f64 = 3.0;

/// How far past its wait the buffer may fill before frames are dropped
/// to catch up, as when the network held some back and then sent them
/// all at once.
const CATCH_UP: Duration = Duration::from_millis(80);

/// How many frames in a row are covered when none come before the
/// buffer waits again from the start.
const COVER_MOST: u32 = 5;

/// How many frames the buffer holds at most: two seconds.
const HOLD_MOST: usize = 100;

/// How much sound is kept queued for the device, ahead of it, and how
/// little before a frame that has not come is covered: more than a sound
/// server takes at once, `CALL_PERIOD` on Linux and about as much on
/// Windows and macOS.
const DEVICE_AHEAD: Duration = Duration::from_millis(30);
const DEVICE_LOW: Duration = Duration::from_millis(15);

/// How often the player looks whether the device needs more.
const LOOK_EVERY: Duration = Duration::from_millis(5);

/// What the buffer gives for the device's next 20 ms.
#[derive(Debug, PartialEq, Eq)]
enum Next {
    Frame(Vec<u8>),
    /// The frame due never came: cover it.
    Missing,
    /// Nothing to play yet.
    Wait,
}

/// Frames waiting to play, by the time the other side took them.
#[derive(Debug, Default)]
struct Jitter {
    frames: BTreeMap<Duration, Vec<u8>>,
    /// The time of the frame due next, once playing.
    next: Option<Duration>,
    /// Frames covered in a row.
    missing: u32,
    /// How unevenly frames come, in seconds, as RTP reckons it, and the
    /// last frame's transit, from `epoch`.
    jitter: f64,
    transit: Option<f64>,
    epoch: Option<Instant>,
    /// How little sound the device may have before a frame not yet come
    /// is covered, which playing starts that much ahead of.
    margin: Duration,
}

impl Jitter {
    /// Takes a frame taken at `time` that came `at`.
    fn arrived(&mut self, time: Duration, data: Vec<u8>, at: Instant) {
        let epoch = *self.epoch.get_or_insert(at);
        let transit = at.duration_since(epoch).as_secs_f64() - time.as_secs_f64();
        if let Some(last) = self.transit {
            self.jitter += ((transit - last).abs() - self.jitter) / 16.0;
        }
        self.transit = Some(transit);
        if self.next.is_some_and(|next| time + FRAME / 2 < next) {
            return;
        }
        self.frames.insert(time, data);
        while self.frames.len() > HOLD_MOST {
            self.frames.pop_first();
        }
    }

    /// How long frames wait to even out the network's jitter.
    fn wait(&self) -> Duration {
        (FRAME + Duration::from_secs_f64(self.jitter * JITTER_TIMES)).clamp(LEAST_WAIT, MOST_WAIT)
    }

    /// How much sound waits from `from` on.
    fn held(&self, from: Duration) -> Duration {
        self.frames
            .last_key_value()
            .map_or(Duration::ZERO, |(last, _)| {
                (*last + FRAME).saturating_sub(from)
            })
    }

    /// The frame due next; when it has not come, a cover if the device
    /// `needs` sound now, or else a wait for it.
    fn next(&mut self, needs: bool) -> Next {
        let next = match self.next {
            Some(next) => next,
            None => {
                let Some((first, _)) = self.frames.first_key_value() else {
                    return Next::Wait;
                };
                // Each frame may then come as late as the wait, and still
                // play before the device runs low.
                let first = *first;
                if self.held(first) < self.wait() + FRAME + self.margin {
                    return Next::Wait;
                }
                first
            }
        };
        // Late frames go, and so does the frame due, when too much waits.
        while self
            .frames
            .first_key_value()
            .is_some_and(|(time, _)| *time + FRAME / 2 <= next)
        {
            self.frames.pop_first();
        }
        let next = if self.held(next) > self.wait() + CATCH_UP {
            self.frames
                .pop_first()
                .map_or(next, |(time, _)| time + FRAME)
        } else {
            next
        };
        let due = self
            .frames
            .first_key_value()
            .is_some_and(|(time, _)| *time < next + FRAME / 2);
        if due && let Some((time, data)) = self.frames.pop_first() {
            self.next = Some(time + FRAME);
            self.missing = 0;
            return Next::Frame(data);
        }
        self.next = Some(next);
        if !needs {
            return Next::Wait;
        }
        self.missing += 1;
        if self.frames.is_empty() && self.missing > COVER_MOST {
            self.next = None;
            self.missing = 0;
            return Next::Wait;
        }
        self.next = Some(next + FRAME);
        Next::Missing
    }
}

/// What the player's thread and the handle share.
struct Shared {
    jitter: Mutex<Jitter>,
    arrived: Condvar,
    stop: AtomicBool,
    volume: AtomicU32,
    muted: AtomicBool,
    /// What plays, for the microphone's echo canceller, and for whatever
    /// else asks for a copy.
    far: FarEnd,
    copy: Mutex<Option<SoundCopy>>,
    /// The player has opened its device and decoder.
    playing: AtomicBool,
    /// Frames covered, as they didn't come in time or wouldn't decode.
    covered: AtomicU64,
}

impl Shared {
    fn jitter(&self) -> MutexGuard<'_, Jitter> {
        self.jitter.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Plays the other side's sound; dropping it stops.
pub struct Hearing {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Hearing {
    /// Plays through output device `device`, by its id, or the system's
    /// default, at `volume` from 0 to 1; nowhere, in time, where no
    /// device opens.
    pub fn start(device: Option<String>, volume: f32, muted: bool) -> Self {
        Self::start_on(volume, muted, move |clock, volume, muted| {
            Output::open_in_periods(clock.clone(), volume, muted, device.as_deref(), CALL_PERIOD)
                .unwrap_or_else(|error| {
                    eprintln!("scramble-media: the call's sound plays nowhere: {error}");
                    Output::silent(clock, volume, muted)
                })
        })
    }

    fn start_on(
        volume: f32,
        muted: bool,
        open: impl FnOnce(Arc<Clock>, f32, bool) -> Output + Send + 'static,
    ) -> Self {
        let shared = Arc::new(Shared {
            jitter: Mutex::new(Jitter::default()),
            arrived: Condvar::new(),
            stop: AtomicBool::new(false),
            volume: AtomicU32::new(volume.clamp(0.0, 1.0).to_bits()),
            muted: AtomicBool::new(muted),
            far: FarEnd::default(),
            copy: Mutex::new(None),
            playing: AtomicBool::new(false),
            covered: AtomicU64::new(0),
        });
        let thread = {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("scramble-call-sound".into())
                .spawn(move || {
                    let clock = Arc::new(Clock::new());
                    clock.set_paused(false);
                    let output = open(
                        clock.clone(),
                        f32::from_bits(shared.volume.load(Ordering::Relaxed)),
                        shared.muted.load(Ordering::Relaxed),
                    );
                    if let Err(error) = play(&output, &clock, &shared) {
                        eprintln!("scramble-media: the call's sound stopped: {error}");
                    }
                })
                .ok()
        };
        Self { shared, thread }
    }

    /// Takes a frame of the other side's sound, taken at `time` by its
    /// clock.
    pub fn heard(&self, time: Duration, data: Vec<u8>) {
        self.shared.jitter().arrived(time, data, Instant::now());
        self.shared.arrived.notify_one();
    }

    pub fn set_volume(&self, volume: f32) {
        self.shared
            .volume
            .store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn set_muted(&self, muted: bool) {
        self.shared.muted.store(muted, Ordering::Relaxed);
    }

    /// What plays, for the microphone's echo canceller: see
    /// [`Speaking::start`](super::Speaking::start).
    pub fn far_end(&self) -> FarEnd {
        self.shared.far.clone()
    }

    /// Hands a copy of what plays to `to` as well.
    pub fn set_copy(&self, to: Option<SoundCopy>) {
        *self
            .shared
            .copy
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = to;
    }

    /// How long the jitter buffer waits now.
    pub fn delay(&self) -> Duration {
        self.shared.jitter().wait()
    }

    /// How many frames were covered so far, as they didn't come in time
    /// or wouldn't decode.
    pub fn covered(&self) -> u64 {
        self.shared.covered.load(Ordering::Relaxed)
    }
}

impl Drop for Hearing {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        self.shared.arrived.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Keeps the device's queue `DEVICE_AHEAD` full from the jitter buffer
/// until stopped.
fn play(output: &Output, clock: &Clock, shared: &Arc<Shared>) -> Result<(), String> {
    let device = output.shared.clone();
    device.set_copy(Some({
        let shared = shared.clone();
        Arc::new(move |samples: &[f32], rate| {
            shared.far.played(samples, rate);
            let copy = shared
                .copy
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            if let Some(copy) = copy {
                copy(samples, rate);
            }
        })
    }));
    let channels = usize::from(device.channels.max(1));
    let frames_in = |span: Duration| (span.as_secs_f64() * f64::from(device.rate)) as usize;
    let (ahead, low) = (frames_in(DEVICE_AHEAD), frames_in(DEVICE_LOW));
    let step = 1.0 / f64::from(device.rate.max(1));
    let mut decoder = SoundDecoder::new()?;
    let mut resampler = Resampler::new(SOUND_RATE, device.rate)?;
    let mut cover = Cover::default();
    let mut position = 0.0;
    shared.jitter().margin = DEVICE_LOW;
    shared.playing.store(true, Ordering::Relaxed);
    while !shared.stop.load(Ordering::Relaxed) {
        device.set_volume(f32::from_bits(shared.volume.load(Ordering::Relaxed)));
        device.set_muted(shared.muted.load(Ordering::Relaxed));
        // The output waits, once it has run dry, until told the sound has
        // come again.
        if device.queued() > 0 {
            clock.end_wait();
        }
        loop {
            let queued = device.queued();
            if queued >= ahead {
                break;
            }
            let next = shared.jitter().next(queued < low);
            let samples = match next {
                Next::Frame(data) => match decoder.decode(&data) {
                    Ok(samples) if !samples.is_empty() => cover.played(samples),
                    _ => {
                        shared.covered.fetch_add(1, Ordering::Relaxed);
                        cover.missing()
                    }
                },
                Next::Missing => {
                    shared.covered.fetch_add(1, Ordering::Relaxed);
                    cover.missing()
                }
                Next::Wait => break,
            };
            let mono = resampler.run(&samples)?;
            let frames = mono.len();
            let spread: Vec<f32> = mono
                .into_iter()
                .flat_map(|sample| std::iter::repeat_n(sample, channels))
                .collect();
            if !device.push(0, position, step, spread, &shared.stop) {
                return Ok(());
            }
            position += frames as f64 * step;
            clock.end_wait();
        }
        let jitter = shared.jitter();
        drop(
            shared
                .arrived
                .wait_timeout(jitter, LOOK_EVERY)
                .unwrap_or_else(PoisonError::into_inner),
        );
    }
    Ok(())
}

/// Covers frames that never came with the last that did.
#[derive(Default)]
struct Cover {
    last: Vec<f32>,
    /// The last frame played was a cover.
    covered: bool,
}

/// How long a frame after a cover takes to come up to full: 2.5 ms.
const RISE: usize = 120;

impl Cover {
    /// A frame that came, risen into after a cover.
    fn played(&mut self, mut samples: Vec<f32>) -> Vec<f32> {
        if std::mem::take(&mut self.covered) {
            for (at, sample) in samples.iter_mut().take(RISE).enumerate() {
                *sample *= at as f32 / RISE as f32;
            }
        }
        self.last.clone_from(&samples);
        samples
    }

    /// The last frame backwards, so it carries on from where the sound
    /// was, fading to nothing; silence after that.
    fn missing(&mut self) -> Vec<f32> {
        self.covered = true;
        if self.last.is_empty() {
            return vec![0.0; SOUND_FRAME];
        }
        let count = self.last.len();
        let cover = self
            .last
            .iter()
            .rev()
            .enumerate()
            .map(|(at, sample)| sample * (1.0 - at as f32 / count as f32))
            .collect();
        self.last.fill(0.0);
        cover
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call::SoundCoder;

    fn at(milliseconds: u64) -> Duration {
        Duration::from_millis(milliseconds)
    }

    fn frame(number: u8) -> Vec<u8> {
        vec![number]
    }

    /// Frames 0 to `count` arriving 20 ms apart, each `late` by its
    /// number's entry, from `start`.
    fn arrive(jitter: &mut Jitter, start: Instant, numbers: impl IntoIterator<Item = (u8, u64)>) {
        for (number, late) in numbers {
            let time = at(u64::from(number) * 20);
            jitter.arrived(time, frame(number), start + time + at(late));
        }
    }

    /// What `count` turns of a device that needs sound each time play.
    fn played(jitter: &mut Jitter, count: usize) -> Vec<Next> {
        (0..count).map(|_| jitter.next(true)).collect()
    }

    #[test]
    fn frames_wait_then_play_in_order() {
        let start = Instant::now();
        let mut jitter = Jitter::default();
        arrive(&mut jitter, start, [(0, 0)]);
        assert_eq!(jitter.next(true), Next::Wait);
        arrive(&mut jitter, start, [(2, 0), (1, 5), (3, 0)]);
        assert_eq!(
            played(&mut jitter, 5),
            [
                Next::Frame(frame(0)),
                Next::Frame(frame(1)),
                Next::Frame(frame(2)),
                Next::Frame(frame(3)),
                Next::Missing,
            ]
        );
    }

    #[test]
    fn a_lost_frame_is_covered_and_a_late_one_dropped() {
        let start = Instant::now();
        let mut jitter = Jitter::default();
        arrive(&mut jitter, start, [(0, 0), (1, 0), (3, 0), (4, 0)]);
        assert_eq!(
            played(&mut jitter, 3),
            [Next::Frame(frame(0)), Next::Frame(frame(1)), Next::Missing]
        );
        arrive(&mut jitter, start, [(2, 60)]);
        assert_eq!(
            played(&mut jitter, 2),
            [Next::Frame(frame(3)), Next::Frame(frame(4))]
        );
    }

    #[test]
    fn after_a_long_gap_it_waits_again() {
        let start = Instant::now();
        let mut jitter = Jitter::default();
        arrive(&mut jitter, start, [(0, 0), (1, 0), (2, 0)]);
        let mut nexts = played(&mut jitter, 3 + COVER_MOST as usize + 1);
        assert_eq!(nexts.pop(), Some(Next::Wait));
        assert!(nexts[3..].iter().all(|next| *next == Next::Missing));
        arrive(&mut jitter, start, [(50, 0)]);
        assert_eq!(jitter.next(true), Next::Wait);
        arrive(&mut jitter, start, [(51, 0), (52, 0)]);
        assert_eq!(jitter.next(true), Next::Frame(frame(50)));
    }

    #[test]
    fn a_frame_not_yet_come_is_waited_for_while_the_device_has_sound() {
        let start = Instant::now();
        let mut jitter = Jitter::default();
        arrive(&mut jitter, start, [(0, 0), (1, 0), (3, 0)]);
        assert_eq!(
            played(&mut jitter, 2),
            [Next::Frame(frame(0)), Next::Frame(frame(1))]
        );
        assert_eq!(jitter.next(false), Next::Wait);
        assert_eq!(jitter.next(false), Next::Wait);
        arrive(&mut jitter, start, [(2, 30)]);
        assert_eq!(jitter.next(false), Next::Frame(frame(2)));
        assert_eq!(jitter.next(false), Next::Frame(frame(3)));
        assert_eq!(jitter.next(false), Next::Wait);
        assert_eq!(jitter.next(true), Next::Missing);
    }

    #[test]
    fn too_much_waiting_drops_frames_to_catch_up() {
        let start = Instant::now();
        let mut jitter = Jitter::default();
        arrive(&mut jitter, start, (0..20).map(|number| (number, 0)));
        let frames: Vec<Next> = played(&mut jitter, 4);
        // 400 ms held, the wait 40 ms: the first frames go, a frame at a time.
        assert_eq!(
            frames,
            [
                Next::Frame(frame(1)),
                Next::Frame(frame(3)),
                Next::Frame(frame(5)),
                Next::Frame(frame(7)),
            ]
        );
    }

    #[test]
    fn uneven_arrival_makes_it_wait_longer() {
        let start = Instant::now();
        let mut jitter = Jitter::default();
        arrive(&mut jitter, start, (0..50).map(|number| (number, 0)));
        assert_eq!(jitter.wait(), LEAST_WAIT);
        let mut uneven = Jitter::default();
        arrive(
            &mut uneven,
            start,
            (0..50).map(|number| (number, if number % 2 == 0 { 0 } else { 60 })),
        );
        assert!(uneven.wait() > at(150), "{:?}", uneven.wait());
    }

    /// A second of tone through the coder, the jitter buffer and a
    /// silent device comes out as the tone, in time.
    #[test]
    fn a_call_hears_what_was_said() {
        let copied = Arc::new(Mutex::new(Vec::<f32>::new()));
        let hearing = Hearing::start_on(1.0, false, |clock, volume, muted| {
            Output::silent(clock, volume, muted)
        });
        hearing.set_copy(Some({
            let copied = copied.clone();
            Arc::new(move |samples: &[f32], _rate| {
                copied.lock().unwrap().extend(samples.iter().step_by(2));
            })
        }));
        let opened = Instant::now();
        while !hearing.shared.playing.load(Ordering::Relaxed) {
            assert!(opened.elapsed() < Duration::from_secs(5));
            std::thread::sleep(at(5));
        }
        let mut coder = SoundCoder::new(32_000).unwrap();
        let tone: Vec<f32> = (0..SOUND_RATE as usize)
            .map(|at| (at as f32 * 440.0 * std::f32::consts::TAU / SOUND_RATE as f32).sin() * 0.5)
            .collect();
        // Heard from the first frame sent on.
        copied.lock().unwrap().clear();
        let start = Instant::now();
        for (number, chunk) in tone.chunks(SOUND_FRAME).enumerate() {
            let time = at(number as u64 * 20);
            for coded in coder.code(chunk, time).unwrap() {
                hearing.heard(coded.time, coded.data);
            }
            if let Some(wait) = (start + time + FRAME).checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
        }
        std::thread::sleep(at(300));
        drop(hearing);
        let copied = copied.lock().unwrap();
        let loud: Vec<usize> = (0..copied.len() / 480)
            .filter(|chunk| {
                let piece = &copied[chunk * 480..(chunk + 1) * 480];
                piece.iter().map(|sample| sample * sample).sum::<f32>() / 480.0 > 0.05
            })
            .collect();
        // About a second of it is loud, from within 200 ms, to the end in
        // time: a few pieces may be covered, as when the sender here runs
        // late while other tests keep the computer busy.
        assert!(
            (88..=101).contains(&loud.len()),
            "{} loud pieces",
            loud.len()
        );
        assert!(loud[0] <= 20, "the tone started {} ms in", loud[0] * 10);
        let span = loud[loud.len() - 1] - loud[0] + 1;
        assert!((95..=105).contains(&span), "the tone lasted {span}0 ms");
        let gaps = loud
            .windows(2)
            .filter(|pair| pair[1] != pair[0] + 1)
            .count();
        assert!(gaps <= 3, "{gaps} gaps: {loud:?}");
    }
}
