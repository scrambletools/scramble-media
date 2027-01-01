//! This side's camera in a call: its pictures coded by the best H.264
//! encoder here, at the rate the network bears, each handed on as it is
//! coded, timed from when the call began.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::picture::{CodedPicture, FULL_SIZE, PictureCoder};
use super::sizes::fit;
use crate::capture::{Camera, Capture, Frames, Preview, Said};

/// How long the coding thread waits for a picture before looking whether
/// to stop.
const TAKE_WAIT: Duration = Duration::from_millis(100);

/// More pictures waiting than this, and those before the last are left out,
/// as what goes out would come later and later.
const MOST_WAITING: usize = 2;

/// Pictures that wait this soon after an encoder opened waited for that.
const OPENING: Duration = Duration::from_secs(1);

/// What the coding thread and the handle share.
#[derive(Default)]
struct Control {
    bits: AtomicU64,
    /// The most a picture measures, its width in the upper half; 0 until the
    /// app says.
    most: AtomicU64,
    key: AtomicBool,
    quit: AtomicBool,
    /// The encoder coding, and why coding stopped, if it did.
    encoder: Mutex<Option<String>>,
    size: Mutex<Option<(u32, u32)>>,
    failed: Mutex<Option<String>>,
}

impl Control {
    fn set_most(&self, most: (u32, u32)) {
        let (width, height) = (most.0.max(most.1), most.0.min(most.1));
        let most = (width.clamp(2, FULL_SIZE.0), height.clamp(2, FULL_SIZE.1));
        self.most.store(
            (u64::from(most.0) << 32) | u64::from(most.1),
            Ordering::Relaxed,
        );
    }

    fn most(&self) -> Option<(u32, u32)> {
        let most = self.most.load(Ordering::Relaxed);
        (most != 0).then_some(((most >> 32) as u32, most as u32))
    }
}

/// A call's camera, and the most it was opened for.
struct Source {
    camera: Camera,
    capture: Arc<Mutex<Capture>>,
    opened_for: (u32, u32),
}

/// The size a recording opens a camera at, as [`Showing::start`] does.
const RECORDING: (u32, u32) = (1920, 1080);

/// The camera's pictures going out; dropping it closes the camera.
pub struct Showing {
    /// Held here too, so the camera stays open once coding has stopped.
    _capture: Arc<Mutex<Capture>>,
    said: Said,
    frames: Arc<Frames>,
    control: Arc<Control>,
    thread: Option<JoinHandle<()>>,
}

impl Showing {
    /// Opens `camera`, handing `send` its pictures coded, at most `rate`
    /// a second at about `bits` a second, timed from `start`; by Cisco's
    /// OpenH264 from `openh264` where no graphics card codes them. They are
    /// [`MOST_SIZE`](super::MOST_SIZE) at most, whatever the bits.
    pub fn start(
        camera: &Camera,
        start: Instant,
        pace: (u32, u64),
        openh264: Option<PathBuf>,
        send: impl FnMut(CodedPicture) + Send + 'static,
    ) -> Result<Self, String> {
        Self::start_with(camera, start, pace, None, openh264, send)
    }

    /// As [`Self::start`], with pictures at most `most` big, as
    /// [`Self::set_most`] has them: [`FULL_SIZE`] for the camera's own.
    pub fn start_up_to(
        most: (u32, u32),
        camera: &Camera,
        start: Instant,
        pace: (u32, u64),
        openh264: Option<PathBuf>,
        send: impl FnMut(CodedPicture) + Send + 'static,
    ) -> Result<Self, String> {
        Self::start_with(camera, start, pace, Some(most), openh264, send)
    }

    fn start_with(
        camera: &Camera,
        start: Instant,
        (rate, bits): (u32, u64),
        most: Option<(u32, u32)>,
        openh264: Option<PathBuf>,
        send: impl FnMut(CodedPicture) + Send + 'static,
    ) -> Result<Self, String> {
        let control = Arc::new(Control {
            bits: AtomicU64::new(bits),
            ..Control::default()
        });
        if let Some(most) = most {
            control.set_most(most);
        }
        let capture = Capture::camera_in_call(camera, control.most())?;
        let (frames, said) = (capture.frames(), capture.said());
        frames.start(Some(Duration::from_secs(1) / rate.max(1)));
        let capture = Arc::new(Mutex::new(capture));
        let source = Source {
            camera: camera.clone(),
            capture: capture.clone(),
            opened_for: control.most().unwrap_or(RECORDING),
        };
        let thread = {
            let (frames, said, control) = (frames.clone(), said.clone(), control.clone());
            std::thread::Builder::new()
                .name("scramble-call-camera".into())
                .spawn(move || {
                    let coder = PictureCoder::new(rate, bits, openh264.as_deref());
                    show((&frames, &said), source, start, coder, &control, send);
                })
                .map_err(|error| error.to_string())?
        };
        Ok(Self {
            _capture: capture,
            said,
            frames,
            control,
            thread: Some(thread),
        })
    }

    /// Codes at about `bits` a second from now on.
    pub fn set_bits(&self, bits: u64) {
        self.control.bits.store(bits, Ordering::Relaxed);
    }

    /// Sends pictures at most `most` big from now on, up to [`FULL_SIZE`]:
    /// the camera opens again where it has more to give, or gives much more
    /// than that takes, and no picture goes out for a moment. They are
    /// smaller while the bits a second are too few for their size, where an
    /// encoder refuses it, and where this computer doesn't keep up.
    pub fn set_most(&self, most: (u32, u32)) {
        self.control.set_most(most);
    }

    /// The size of the pictures going out, once any have.
    pub fn size(&self) -> Option<(u32, u32)> {
        *self
            .control
            .size
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Makes the next picture a key picture, as the other side asks when
    /// it has lost one.
    pub fn want_key(&self) {
        self.control.key.store(true, Ordering::Relaxed);
    }

    /// The camera's latest picture, small, for this side to see itself.
    pub fn preview(&self) -> Option<Arc<Preview>> {
        self.said.preview()
    }

    /// The encoder coding the pictures, once one is.
    pub fn encoder(&self) -> Option<String> {
        self.control
            .encoder
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Why no more pictures go out, once none do: the camera ended, or no
    /// encoder here codes them.
    pub fn ended_because(&self) -> Option<String> {
        self.said.ended_because().or_else(|| {
            self.control
                .failed
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        })
    }
}

impl Drop for Showing {
    fn drop(&mut self) {
        self.control.quit.store(true, Ordering::Relaxed);
        self.frames.end();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Source {
    /// Whether the camera gives less than a call of at most `most` takes and
    /// has more, or much more than it takes, when it gives pictures of `size`.
    fn needs_opening(&self, size: (u32, u32), most: (u32, u32)) -> bool {
        let area = |(width, height): (u32, u32)| u64::from(width) * u64::from(height);
        let taken = area(fit(size, most));
        let gives_all = area(fit(size, self.opened_for)) < area(size)
            || size.0.max(size.1) >= self.opened_for.0
            || size.0.min(size.1) >= self.opened_for.1;
        let larger = most.0 > self.opened_for.0 || most.1 > self.opened_for.1;
        (larger && gives_all && taken == area(size)) || taken * 2 <= area(size)
    }

    /// Opens the camera again where a call of at most `most` needs that, as
    /// it was where it won't.
    fn follow(&mut self, said: &Said, most: (u32, u32)) {
        if said.ended_because().is_some() {
            return;
        }
        if !said
            .size()
            .is_some_and(|size| self.needs_opening(size, most))
        {
            return;
        }
        let mut capture = self.capture.lock().unwrap_or_else(PoisonError::into_inner);
        let opened = capture.reopen(&self.camera, most).map(|()| most);
        match opened.or_else(|error| {
            eprintln!("scramble-media: {} again: {error}", self.camera.name);
            capture
                .reopen(&self.camera, self.opened_for)
                .map(|()| self.opened_for)
        }) {
            Ok(opened_for) => self.opened_for = opened_for,
            Err(error) => said.end(error),
        }
    }
}

fn show(
    (frames, said): (&Frames, &Said),
    mut source: Source,
    start: Instant,
    mut coder: PictureCoder,
    control: &Control,
    mut send: impl FnMut(CodedPicture),
) {
    let mut most = control.most();
    if let Some(most) = most {
        coder.set_most(most);
    }
    let mut opened = Instant::now();
    while !control.quit.load(Ordering::Relaxed) {
        let wanted = control.most();
        if most != wanted
            && let Some(wanted) = wanted
            && said.size().is_some()
        {
            most = Some(wanted);
            coder.set_most(wanted);
            source.follow(said, wanted);
        }
        let mut taken = frames.take(TAKE_WAIT);
        if most.is_some()
            && taken.len() > MOST_WAITING
            && let Some(last) = taken.pop()
        {
            if opened.elapsed() > OPENING {
                coder.fell_behind((last.1.width(), last.1.height()));
            }
            taken = vec![last];
        }
        for (at, frame) in taken {
            if control.key.swap(false, Ordering::Relaxed) {
                coder.want_key();
            }
            coder.set_bits(control.bits.load(Ordering::Relaxed));
            match coder.code(&frame, at.saturating_duration_since(start)) {
                Ok(coded) => coded.into_iter().for_each(&mut send),
                // A failing encoder makes way for the next; with none
                // left, coding stops.
                Err(error) if coder.encoder().is_none() && !coder.has_candidates() => {
                    *control
                        .failed
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner) = Some(error);
                    return;
                }
                Err(_) => {}
            }
            *control
                .encoder
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = coder.encoder().map(ToString::to_string);
            let size = coder.size();
            let mut had = control.size.lock().unwrap_or_else(PoisonError::into_inner);
            if *had != size {
                opened = Instant::now();
            }
            *had = size;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpeg_next as ffmpeg;

    /// FFmpeg's test picture, read in real time as a camera's come, goes
    /// out as pictures a decoder takes, a key one first, and another when
    /// asked for, timed as they were taken.
    #[test]
    fn a_camera_goes_out_coded() {
        crate::init();
        let camera = Camera {
            input: "lavfi".to_owned(),
            id: "testsrc2=s=640x480:r=30,realtime".to_owned(),
            name: "test".to_owned(),
        };
        let coded = Arc::new(Mutex::new(Vec::<CodedPicture>::new()));
        let start = Instant::now();
        let showing = {
            let coded = coded.clone();
            Showing::start(&camera, start, (30, 800_000), None, move |picture| {
                coded.lock().unwrap().push(picture);
            })
            .unwrap()
        };
        std::thread::sleep(Duration::from_millis(800));
        showing.want_key();
        showing.set_bits(400_000);
        std::thread::sleep(Duration::from_millis(700));
        let encoder = showing.encoder();
        let ended = showing.ended_because();
        if let Some(reason) = &ended
            && reason.starts_with("no H.264 encoder opens here")
        {
            eprintln!("skipped: {reason}");
            return;
        }
        assert_eq!(ended, None);
        drop(showing);
        let whole = start.elapsed();
        let coded = coded.lock().unwrap();
        eprintln!(
            "{encoder:?}: {} pictures, key at {:?}",
            coded.len(),
            (0..coded.len())
                .filter(|at| coded[*at].key)
                .collect::<Vec<_>>()
        );
        assert!(encoder.is_some());
        // FFmpeg's test camera gives fewer where sleeps run late.
        let least = if crate::sleeps_in_time() { 25 } else { 8 };
        assert!(
            (least..=50).contains(&coded.len()),
            "{} pictures",
            coded.len()
        );
        assert!(coded[0].key);
        assert!(coded[5..].iter().any(|picture| picture.key));
        assert!(coded.windows(2).all(|pair| pair[0].time < pair[1].time));
        assert!(coded.last().unwrap().time < whole);
        let codec = ffmpeg::decoder::find(ffmpeg::codec::Id::H264).unwrap();
        let mut decoder = ffmpeg::codec::Context::new_with_codec(codec)
            .decoder()
            .video()
            .unwrap();
        let mut frame = ffmpeg::frame::Video::empty();
        let mut decoded = 0;
        for picture in coded.iter() {
            decoder
                .send_packet(&ffmpeg::Packet::copy(&picture.data))
                .unwrap();
            while decoder.receive_frame(&mut frame).is_ok() {
                assert_eq!((frame.width(), frame.height()), (640, 480));
                decoded += 1;
            }
        }
        decoder.send_eof().unwrap();
        while decoder.receive_frame(&mut frame).is_ok() {
            decoded += 1;
        }
        assert_eq!(decoded, coded.len());
    }

    /// A call's pictures, and the preview, turn with the phone.
    #[cfg(target_os = "android")]
    #[test]
    #[ignore = "opens the cameras"]
    fn cameras_open_and_turn_in_mid_call() {
        crate::camera_android::answer_binder();
        for camera in crate::capture::cameras() {
            for most in [None, Some(FULL_SIZE)] {
                crate::android::set_display_rotation(0);
                let pace = (30, 2_500_000);
                let start = Instant::now();
                let send = |_| {};
                let showing = match most {
                    None => Showing::start(&camera, start, pace, None, send),
                    Some(most) => Showing::start_up_to(most, &camera, start, pace, None, send),
                }
                .unwrap();
                let waited = Instant::now();
                let tall = |(width, height): (u32, u32)| width < height;
                let first = loop {
                    if let Some(size) = showing.size() {
                        break tall(size);
                    }
                    assert!(waited.elapsed() < Duration::from_secs(20), "no picture");
                    std::thread::sleep(Duration::from_millis(20));
                };
                for quarters in [0, 1, 2, 3, 0] {
                    crate::android::set_display_rotation(quarters);
                    let upright = |size| (tall(size) == first) == quarters.is_multiple_of(2);
                    let waited = Instant::now();
                    while !(showing.size().is_some_and(upright)
                        && showing
                            .preview()
                            .is_some_and(|seen| upright((seen.width, seen.height))))
                    {
                        assert_eq!(showing.ended_because(), None);
                        assert!(
                            waited.elapsed() < Duration::from_secs(10),
                            "{}: {:?} at {quarters}",
                            camera.name,
                            showing.size(),
                        );
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    eprintln!("{} at {quarters}: {:?}", camera.name, showing.size());
                }
            }
        }
    }

    /// The camera opens again as the most changes, and its pictures go on.
    #[test]
    fn the_size_changes_in_mid_call() {
        crate::init();
        let camera = Camera {
            input: "lavfi".to_owned(),
            id: "testsrc2=s=1920x1088:r=5,realtime".to_owned(),
            name: "test".to_owned(),
        };
        let coded = Arc::new(Mutex::new(Vec::<CodedPicture>::new()));
        let showing = {
            let coded = coded.clone();
            Showing::start_up_to(
                FULL_SIZE,
                &camera,
                Instant::now(),
                (5, 15_000_000),
                None,
                move |picture| coded.lock().unwrap().push(picture),
            )
            .unwrap()
        };
        let until = |width: u32| {
            let waited = Instant::now();
            while showing.size().is_none_or(|size| size.0 != width) {
                if let Some(reason) = showing.ended_because() {
                    eprintln!("skipped: {reason}");
                    return false;
                }
                assert!(
                    waited.elapsed() < Duration::from_secs(20),
                    "{:?}, not {width} wide",
                    showing.size()
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            true
        };
        if !until(1920) {
            return;
        }
        let narrow = super::super::sizes::fit((1920, 1088), (1280, 720)).0;
        let narrow = narrow & !if cfg!(target_os = "android") { 15 } else { 1 };
        showing.set_most((1280, 720));
        assert!(until(narrow));
        showing.set_most(FULL_SIZE);
        assert!(until(1920));
        let before = coded.lock().unwrap().len();
        let waited = Instant::now();
        while coded.lock().unwrap().len() < before + 3 {
            assert!(waited.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(showing.ended_because(), None);
        drop(showing);
        let coded = coded.lock().unwrap();
        assert!(coded.windows(2).all(|pair| pair[0].time < pair[1].time));
    }

    #[test]
    fn a_camera_opens_again_only_where_that_helps() {
        let opened_for = |opened_for| Source {
            camera: Camera {
                input: String::new(),
                id: String::new(),
                name: String::new(),
            },
            capture: Arc::new(Mutex::new(Capture::handed().0)),
            opened_for,
        };
        let usual = opened_for((1280, 720));
        assert!(usual.needs_opening((1280, 720), FULL_SIZE));
        assert!(usual.needs_opening((720, 1280), FULL_SIZE));
        // It gave less than asked for, so it has no more.
        assert!(!usual.needs_opening((640, 480), FULL_SIZE));
        assert!(!usual.needs_opening((1280, 720), (1280, 720)));
        // It gives more than that takes, but not much.
        assert!(!usual.needs_opening((1920, 1080), (1600, 900)));
        let full = opened_for(FULL_SIZE);
        assert!(full.needs_opening((3840, 2160), (1920, 1080)));
        assert!(full.needs_opening((1920, 1080), (1280, 720)));
        assert!(!full.needs_opening((1280, 720), (1280, 720)));
    }
}
