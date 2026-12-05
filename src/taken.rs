//! When a camera took a picture, from the time its device stamped on it,
//! so a call's pictures are due a fixed time after they were taken rather
//! than after plaa got them. FFmpeg stamps a Linux camera's pictures with
//! the wall clock at capture, or passes on the kernel's monotonic stamp,
//! and AVFoundation stamps a Mac's with the host clock. A stamp that is
//! no moment of the last second on either clock, as a device counting
//! from its own start gives, leaves the picture taken as it came.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ffmpeg_next as ffmpeg;

/// The oldest a picture is believed by its stamp.
const OLDEST: Duration = Duration::from_secs(1);

/// The picture whose stamp is told, a second's worth in, past the first
/// ones a camera starting sends late.
const TOLD_AT: u32 = 30;

/// The moment a picture was taken `ago` before `now`, or `now` where that
/// is longer ago than a picture can be, or none.
pub(crate) fn taken_ago(ago: Option<Duration>, now: Instant) -> Instant {
    ago.filter(|ago| *ago <= OLDEST)
        .and_then(|ago| now.checked_sub(ago))
        .unwrap_or(now)
}

/// How long before `now` a stamp of `stamp` in `time_base` seconds of a
/// clock reading `now` was, in nanoseconds, negative for one ahead; none
/// for a time base of nothing.
fn age(stamp: i64, time_base: ffmpeg::Rational, now: Duration) -> Option<i128> {
    let numerator = i128::from(time_base.numerator());
    let denominator = i128::from(time_base.denominator());
    if numerator <= 0 || denominator <= 0 {
        return None;
    }
    let stamp = i128::from(stamp) * numerator * 1_000_000_000 / denominator;
    Some(i128::try_from(now.as_nanos()).ok()? - stamp)
}

/// An age that reads as a moment of the last second.
fn recent(age: Option<i128>) -> Option<Duration> {
    let age = u64::try_from(age?).ok().map(Duration::from_nanos)?;
    (age <= OLDEST).then_some(age)
}

/// The monotonic clock, as Linux stamps a camera's pictures with it.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn monotonic() -> Option<Duration> {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a timespec for the call to write.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) } != 0 {
        return None;
    }
    Some(Duration::new(
        u64::try_from(now.tv_sec).ok()?,
        u32::try_from(now.tv_nsec).ok()?,
    ))
}

#[cfg(not(target_os = "linux"))]
fn monotonic() -> Option<Duration> {
    None
}

/// A camera's stamps read for when it took its pictures, telling once,
/// a second in, which clock they keep and how long before plaa got each
/// picture it took it.
pub(crate) struct Stamps {
    camera: String,
    pictures: u32,
}

impl Stamps {
    pub(crate) fn new(camera: &str) -> Self {
        Stamps {
            camera: camera.to_owned(),
            pictures: 0,
        }
    }

    /// The moment a picture FFmpeg stamped `stamp`, in `time_base`, was
    /// taken: its capture where the stamp reads as the wall clock's or the
    /// monotonic one's, else now.
    pub(crate) fn taken(&mut self, stamp: Option<i64>, time_base: ffmpeg::Rational) -> Instant {
        let now = Instant::now();
        let wall = SystemTime::now().duration_since(UNIX_EPOCH).ok();
        let monotonic = monotonic();
        let of = |clock: Option<Duration>| age(stamp?, time_base, clock?);
        let (wall, monotonic) = (of(wall), of(monotonic));
        let ago = recent(wall).or(recent(monotonic));
        self.pictures = self.pictures.saturating_add(1);
        if self.pictures == TOLD_AT {
            self.tell(stamp, wall, monotonic, ago);
        }
        taken_ago(ago, now)
    }

    fn tell(
        &self,
        stamp: Option<i64>,
        wall: Option<i128>,
        monotonic: Option<i128>,
        ago: Option<Duration>,
    ) {
        let camera = &self.camera;
        let ms = |age: Option<i128>| {
            age.map_or_else(
                || "none".to_owned(),
                |age| format!("{:.1} ms", age as f64 / 1e6),
            )
        };
        match ago {
            Some(ago) => eprintln!(
                "plaa: {camera} took its pictures {:.1} ms before plaa got them, by its stamps",
                ago.as_secs_f64() * 1e3
            ),
            None => eprintln!(
                "plaa: {camera}'s pictures count as taken when they come: its stamp {stamp:?} \
                 reads {} on the wall clock and {} on the monotonic one",
                ms(wall),
                ms(monotonic)
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MICROS: ffmpeg::Rational = ffmpeg::Rational(1, 1_000_000);

    #[test]
    fn a_stamp_of_the_last_second_is_when_it_was_taken() {
        let wall = Duration::from_secs(1_765_000_000);
        let stamp = (wall - Duration::from_millis(30)).as_micros() as i64;
        assert_eq!(
            recent(age(stamp, MICROS, wall)),
            Some(Duration::from_millis(30))
        );
        let now = Instant::now();
        assert_eq!(
            taken_ago(Some(Duration::from_millis(30)), now),
            now - Duration::from_millis(30)
        );
    }

    #[test]
    fn a_stamp_of_another_clock_leaves_it_taken_now() {
        let now = Instant::now();
        let wall = Duration::from_secs(1_765_000_000);
        // Counted from the device's start: long ago on the wall clock.
        let ago = recent(age(12_345_678, MICROS, wall));
        assert_eq!(taken_ago(ago, now), now);
        // In the future.
        let later = (wall + Duration::from_millis(5)).as_micros() as i64;
        assert_eq!(recent(age(later, MICROS, wall)), None);
        // No time base.
        assert_eq!(age(1, ffmpeg::Rational(0, 1), wall), None);
        assert_eq!(taken_ago(None, now), now);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_monotonic_stamp_counts_too() {
        let mono = monotonic().expect("the monotonic clock");
        let stamp = (mono - Duration::from_millis(40)).as_micros() as i64;
        let mut stamps = Stamps::new("a camera");
        let before = Instant::now();
        let taken = stamps.taken(Some(stamp), MICROS);
        let ago = before.saturating_duration_since(taken);
        assert!(
            ago >= Duration::from_millis(39) && ago <= Duration::from_millis(41),
            "{ago:?}"
        );
    }
}
