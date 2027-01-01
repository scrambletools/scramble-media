//! How large a call's pictures are coded: as large as allowed while the bits a second are enough for it, the encoder takes it and the computer keeps up.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Each size, the largest first, with the fewest bits a second it takes at 30 pictures a second.
const STEPS: [((u32, u32), u64); 7] = [
    ((3840, 2160), 10_000_000),
    ((2560, 1440), 5_000_000),
    ((1920, 1080), 2_500_000),
    ((1280, 720), 1_000_000),
    ((960, 540), 600_000),
    ((640, 360), 300_000),
    ((480, 272), 0),
];

/// How many more bits than it takes a larger size waits for, and for how long.
const SLACK: f64 = 1.25;
const RISE_AFTER: Duration = Duration::from_secs(5);
/// How long after the last change the size falls, unless the bits are this far below what it takes.
const FALL_AFTER: Duration = Duration::from_secs(3);
const FALL_AT_ONCE: f64 = 0.6;

/// Falling behind this often in this long makes the pictures smaller for good.
const BEHIND: usize = 5;
const BEHIND_WITHIN: Duration = Duration::from_secs(5);

pub(super) struct Sizes {
    most: (u32, u32),
    rate: u32,
    step: Option<usize>,
    changed: Instant,
    enough_since: Option<Instant>,
    /// The first step this computer keeps up with.
    kept_up: usize,
    behind: VecDeque<Instant>,
}

impl Sizes {
    pub fn new(most: (u32, u32), rate: u32) -> Self {
        Self {
            most: (most.0.max(most.1), most.0.min(most.1)),
            rate,
            step: None,
            changed: Instant::now(),
            enough_since: None,
            kept_up: 0,
            behind: VecDeque::new(),
        }
    }

    fn takes(&self, step: usize) -> f64 {
        STEPS[step].1 as f64 * f64::from(self.rate) / 30.0
    }

    /// Follows `bits` a second, as they are at `now`.
    pub fn follow(&mut self, bits: u64, now: Instant) {
        let bits = bits as f64;
        let first = |slack: f64| {
            (0..STEPS.len())
                .find(|step| bits >= self.takes(*step) * slack)
                .unwrap_or(STEPS.len() - 1)
        };
        let Some(step) = self.step else {
            self.step = Some(first(1.0));
            self.changed = now;
            return;
        };
        let (fall, rise) = (first(1.0), first(SLACK));
        if fall > step {
            self.enough_since = None;
            if bits < self.takes(step) * FALL_AT_ONCE
                || now.saturating_duration_since(self.changed) >= FALL_AFTER
            {
                self.step = Some(fall);
                self.changed = now;
            }
        } else if rise < step {
            let since = *self.enough_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= RISE_AFTER {
                self.step = Some(rise);
                self.changed = now;
                self.enough_since = None;
            }
        } else {
            self.enough_since = None;
        }
    }

    /// The step pictures are coded at by an encoder that takes none before `refused`.
    fn at(&self, refused: usize) -> usize {
        self.step.unwrap_or(0).max(self.kept_up).max(refused)
    }

    /// The most a picture may measure for an encoder that takes none before `refused`.
    pub fn most(&self, refused: usize) -> (u32, u32) {
        self.most_at(self.at(refused))
    }

    fn most_at(&self, step: usize) -> (u32, u32) {
        let (width, height) = STEPS[step].0;
        (width.min(self.most.0), height.min(self.most.1))
    }

    /// The first step after the one now that makes pictures of `shape` smaller.
    pub fn smaller(&self, refused: usize, shape: (u32, u32)) -> Option<usize> {
        let now = self.at(refused);
        let size = fit(shape, self.most_at(now));
        (now + 1..STEPS.len()).find(|step| fit(shape, self.most_at(*step)) != size)
    }

    /// Notes that pictures of `shape` came faster than they were coded at `now`, which makes them smaller once it goes on.
    pub fn fell_behind(&mut self, refused: usize, shape: (u32, u32), now: Instant) {
        self.behind.push_back(now);
        while self
            .behind
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) > BEHIND_WITHIN)
        {
            self.behind.pop_front();
        }
        if self.behind.len() >= BEHIND {
            self.behind.clear();
            if let Some(step) = self.smaller(refused, shape) {
                self.kept_up = step;
            }
        }
    }
}

/// The size of a picture of `shape` no larger than `most`, turned on its side for one taller than wide, its shape kept.
pub(crate) fn fit(shape: (u32, u32), most: (u32, u32)) -> (u32, u32) {
    let most = if shape.1 > shape.0 {
        (most.1, most.0)
    } else {
        most
    };
    let (width, height) = (u64::from(shape.0.max(2)), u64::from(shape.1.max(2)));
    let fit_width = u64::from(most.0).min(width);
    let fit_height = u64::from(most.1).min(height);
    let (width, height) = if fit_width * height <= fit_height * width {
        (fit_width, (fit_width * height + width / 2) / width)
    } else {
        ((fit_height * width + height / 2) / height, fit_height)
    };
    let small = |value| u32::try_from(value).unwrap_or(u32::MAX);
    (small(width), small(height))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: (u32, u32) = (3840, 2160);

    fn after(start: Instant, seconds: u64) -> Instant {
        start + Duration::from_secs(seconds)
    }

    #[test]
    fn the_size_follows_the_bits_without_flapping() {
        let start = Instant::now();
        let mut sizes = Sizes::new(FULL, 30);
        sizes.follow(1_200_000, start);
        assert_eq!(sizes.most(0), (1280, 720));
        sizes.follow(15_000_000, after(start, 1));
        sizes.follow(15_000_000, after(start, 5));
        assert_eq!(sizes.most(0), (1280, 720));
        sizes.follow(15_000_000, after(start, 6));
        assert_eq!(sizes.most(0), FULL);
        // A little below, soon after a change, waits; then it falls.
        sizes.follow(9_000_000, after(start, 7));
        assert_eq!(sizes.most(0), FULL);
        sizes.follow(9_000_000, after(start, 9));
        assert_eq!(sizes.most(0), (2560, 1440));
        // Enough for a larger size, but not with slack.
        for second in 10..60 {
            sizes.follow(11_000_000, after(start, second));
        }
        assert_eq!(sizes.most(0), (2560, 1440));
        // Far below falls at once, however far.
        sizes.follow(200_000, after(start, 60));
        assert_eq!(sizes.most(0), (480, 272));
    }

    #[test]
    fn a_rise_waits_for_bits_that_last() {
        let start = Instant::now();
        let mut sizes = Sizes::new(FULL, 30);
        sizes.follow(1_200_000, start);
        for second in 1..60 {
            let bits = if second % 4 == 0 {
                1_200_000
            } else {
                15_000_000
            };
            sizes.follow(bits, after(start, second));
        }
        assert_eq!(sizes.most(0), (1280, 720));
    }

    #[test]
    fn no_picture_is_larger_than_allowed() {
        let mut sizes = Sizes::new((1600, 900), 30);
        sizes.follow(50_000_000, Instant::now());
        assert_eq!(sizes.most(0), (1600, 900));
        assert_eq!(sizes.most(3), (1280, 720));
    }

    #[test]
    fn a_smaller_step_is_one_that_changes_the_picture() {
        let mut sizes = Sizes::new(FULL, 30);
        sizes.follow(50_000_000, Instant::now());
        assert_eq!(sizes.smaller(0, (3840, 2160)), Some(1));
        assert_eq!(sizes.smaller(0, (1920, 1080)), Some(3));
        assert_eq!(sizes.smaller(0, (1080, 1920)), Some(3));
        assert_eq!(sizes.smaller(6, (1920, 1080)), None);
    }

    #[test]
    fn a_computer_that_falls_behind_gets_smaller_pictures() {
        let start = Instant::now();
        let mut sizes = Sizes::new(FULL, 30);
        sizes.follow(50_000_000, start);
        for second in 0..20 {
            sizes.fell_behind(0, FULL, after(start, second * 2));
        }
        assert_eq!(sizes.most(0), FULL);
        for second in 40..45 {
            sizes.fell_behind(0, FULL, after(start, second));
        }
        assert_eq!(sizes.most(0), (2560, 1440));
        sizes.follow(50_000_000, after(start, 100));
        sizes.follow(50_000_000, after(start, 200));
        assert_eq!(sizes.most(0), (2560, 1440));
    }
}
