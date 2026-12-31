use std::sync::mpsc::channel;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::{Error, Picture, Result, system};

const WAIT: Duration = Duration::from_secs(1);

/// Where one thread leaves the newest picture for another.
#[derive(Default)]
pub(crate) struct Frames {
    newest: Mutex<Newest>,
    fresh: Condvar,
}

#[derive(Default)]
struct Newest {
    picture: Option<Picture>,
    has_ended: bool,
}

impl Frames {
    fn lock(&self) -> MutexGuard<'_, Newest> {
        self.newest.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn give(&self, picture: Picture) {
        self.lock().picture = Some(picture);
        self.fresh.notify_all();
    }

    pub fn end(&self) {
        *self.lock() = Newest {
            picture: None,
            has_ended: true,
        };
        self.fresh.notify_all();
    }

    pub fn has_ended(&self) -> bool {
        self.lock().has_ended
    }

    /// Waits up to a second.
    pub fn take(&self) -> Option<Picture> {
        let nothing_new = |newest: &mut Newest| newest.picture.is_none() && !newest.has_ended;
        let (mut newest, _) = self
            .fresh
            .wait_timeout_while(self.lock(), WAIT, nothing_new)
            .unwrap_or_else(PoisonError::into_inner);
        newest.picture.take()
    }
}

/// The size that fits a side, in the same shape.
pub(crate) fn fitted((width, height): (u32, u32), side: u32) -> (u32, u32) {
    let longer = width.max(height).max(side);
    let fit = |length: u32| (length * side / longer).max(2);
    (fit(width), fit(height))
}

/// Where a texture holds the pictures of a camera when the screen is turned by so many quarters, and as in a mirror if
/// asked.
#[cfg(any(target_os = "android", test))]
pub(crate) fn turned(placing: &[f32; 16], screen: u8, mirrored: bool) -> [f32; 16] {
    let place = |across: f32, up: f32| {
        let across = if mirrored { 1.0 - across } else { across };
        let (across, up) = match screen % 4 {
            0 => (across, up),
            1 => (up, 1.0 - across),
            2 => (1.0 - across, 1.0 - up),
            _ => (1.0 - up, across),
        };
        std::array::from_fn::<f32, 4, _>(|row| {
            placing[row] * across + placing[4 + row] * up + placing[12 + row]
        })
    };
    let (start, right, top) = (place(0.0, 0.0), place(1.0, 0.0), place(0.0, 1.0));
    std::array::from_fn(|at| {
        let row = at % 4;
        match at / 4 {
            0 => right[row] - start[row],
            1 => top[row] - start[row],
            2 => placing[at],
            _ => start[row],
        }
    })
}

#[cfg(any(target_os = "android", target_os = "linux", windows, test))]
/// Makes one pixel of so many squared that the picture fits the side.
pub(crate) fn shrunk(picture: Picture, side: u32) -> Picture {
    let step = picture.width.max(picture.height).div_ceil(side).max(1);
    if step == 1 {
        return picture;
    }
    let (width, height) = (picture.width / step, picture.height / step);
    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
    for row in 0..height {
        for column in 0..width {
            let mut sums = [0; 4];
            for within in 0..step {
                let at = (((row * step + within) * picture.width + column * step) * 4) as usize;
                let part = &picture.pixels[at..at + step as usize * 4];
                for pixel in part.as_chunks::<4>().0 {
                    for (sum, &shade) in sums.iter_mut().zip(pixel) {
                        *sum += u32::from(shade);
                    }
                }
            }
            pixels.extend(sums.map(|sum| (sum / (step * step)) as u8));
        }
    }
    Picture {
        width,
        height,
        pixels,
    }
}

/// The camera, off until it starts.
#[derive(Default)]
pub struct Camera(Mutex<Option<(Arc<Frames>, JoinHandle<()>)>>);

impl Camera {
    fn lock(&self) -> MutexGuard<'_, Option<(Arc<Frames>, JoinHandle<()>)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Of several cameras, `front` picks the one that looks at the person. `side` is the longer side of its pictures.
    pub fn start(&self, front: bool, side: u32) -> Result<()> {
        self.stop();
        let frames = Arc::new(Frames::default());
        let (started, starts) = channel();
        let given = frames.clone();
        let running = std::thread::spawn(move || system::run_camera(front, side, &given, &started));
        starts.recv().unwrap_or(Err(Error::Unavailable))?;
        *self.lock() = Some((frames, running));
        Ok(())
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn of(frames: Arc<Frames>) -> Self {
        Self(Mutex::new(Some((frames, std::thread::spawn(|| {})))))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn has_ended(&self) -> bool {
        self.lock()
            .as_ref()
            .is_none_or(|(frames, _)| frames.has_ended())
    }

    /// The next picture nobody has taken, waiting up to a second for it.
    pub fn picture(&self) -> Option<Picture> {
        let frames = self.lock().as_ref()?.0.clone();
        frames.take()
    }

    /// Returns once others can use the camera.
    pub fn stop(&self) {
        let running = self.lock().take();
        if let Some((frames, running)) = running {
            frames.end();
            let _ = running.join();
        }
    }
}

impl Drop for Camera {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_fit() {
        assert_eq!(fitted((1920, 1080), 640), (640, 360));
        assert_eq!(fitted((1080, 1920), 640), (360, 640));
        assert_eq!(fitted((320, 240), 640), (320, 240));
        assert_eq!(fitted((3840, 2160), 8192), (3840, 2160));
    }

    #[test]
    fn a_camera_turns_back_with_the_screen() {
        let whole = std::array::from_fn(|at| f32::from(u8::from(at % 5 == 0)));
        let seen = |screen, mirrored| {
            let placing = turned(&whole, screen, mirrored);
            let place = |across: f32, up: f32| {
                [0, 1].map(|row| placing[row] * across + placing[4 + row] * up + placing[12 + row])
            };
            // What is seen at the bottom left, and right of it.
            (place(0.0, 0.0), place(1.0, 0.0))
        };
        assert_eq!(seen(0, false), ([0.0, 0.0], [1.0, 0.0]));
        assert_eq!(seen(0, true), ([1.0, 0.0], [0.0, 0.0]));
        assert_eq!(seen(1, false), ([0.0, 1.0], [0.0, 0.0]));
        assert_eq!(seen(1, true), ([0.0, 0.0], [0.0, 1.0]));
        assert_eq!(seen(2, false), ([1.0, 1.0], [0.0, 1.0]));
        assert_eq!(seen(3, false), ([1.0, 0.0], [1.0, 1.0]));
        assert_eq!(turned(&turned(&whole, 1, false), 3, false), whole);
    }

    #[test]
    fn a_shrunk_picture_keeps_its_shape() {
        let pixels = (0..8 * 4).flat_map(|at| [at * 2, 0, 0, 255]).collect();
        let picture = Picture {
            width: 8,
            height: 4,
            pixels,
        };
        let small = shrunk(picture.clone(), 4);
        assert_eq!((small.width, small.height), (4, 2));
        assert_eq!(small.pixels[..8], [9, 0, 0, 255, 13, 0, 0, 255]);
        assert_eq!(small.pixels[16], 41);
        assert_eq!(shrunk(picture.clone(), 8), picture);
    }
}
