//! This side's camera in a call: its pictures coded by the best H.264
//! encoder here, at the rate the network bears, each handed on as it is
//! coded, timed from when the call began.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::picture::{CodedPicture, PictureCoder};
use crate::capture::{Camera, Capture, Frames, Preview};

/// How long the coding thread waits for a picture before looking whether
/// to stop.
const TAKE_WAIT: Duration = Duration::from_millis(100);

/// What the coding thread and the handle share.
#[derive(Default)]
struct Control {
    bits: AtomicU64,
    key: AtomicBool,
    quit: AtomicBool,
    /// The encoder coding, and why coding stopped, if it did.
    encoder: Mutex<Option<String>>,
    failed: Mutex<Option<String>>,
}

/// The camera's pictures going out; dropping it closes the camera.
pub struct Showing {
    capture: Capture,
    frames: Arc<Frames>,
    control: Arc<Control>,
    thread: Option<JoinHandle<()>>,
}

impl Showing {
    /// Opens `camera`, handing `send` its pictures coded, at most `rate`
    /// a second at about `bits` a second, timed from `start`; by Cisco's
    /// OpenH264 from `openh264` where no graphics card codes them.
    pub fn start(
        camera: &Camera,
        start: Instant,
        (rate, bits): (u32, u64),
        openh264: Option<PathBuf>,
        send: impl FnMut(CodedPicture) + Send + 'static,
    ) -> Result<Self, String> {
        let capture = Capture::camera(camera)?;
        let frames = capture.frames();
        frames.start(Some(Duration::from_secs(1) / rate.max(1)));
        let control = Arc::new(Control {
            bits: AtomicU64::new(bits),
            ..Control::default()
        });
        let thread = {
            let (frames, control) = (frames.clone(), control.clone());
            std::thread::Builder::new()
                .name("scramble-call-camera".into())
                .spawn(move || {
                    let coder = PictureCoder::new(rate, bits, openh264.as_deref());
                    show(&frames, start, coder, &control, send);
                })
                .map_err(|error| error.to_string())?
        };
        Ok(Self {
            capture,
            frames,
            control,
            thread: Some(thread),
        })
    }

    /// Codes at about `bits` a second from now on.
    pub fn set_bits(&self, bits: u64) {
        self.control.bits.store(bits, Ordering::Relaxed);
    }

    /// Makes the next picture a key picture, as the other side asks when
    /// it has lost one.
    pub fn want_key(&self) {
        self.control.key.store(true, Ordering::Relaxed);
    }

    /// The camera's latest picture, small, for this side to see itself.
    pub fn preview(&self) -> Option<Arc<Preview>> {
        self.capture.preview()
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
        self.capture.ended_because().or_else(|| {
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

fn show(
    frames: &Frames,
    start: Instant,
    mut coder: PictureCoder,
    control: &Control,
    mut send: impl FnMut(CodedPicture),
) {
    while !control.quit.load(Ordering::Relaxed) {
        for (at, frame) in frames.take(TAKE_WAIT) {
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
}
