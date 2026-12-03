//! A camera's pictures as the camera codes them, H.264 or MJPEG, read
//! through FFmpeg's device input and handed on untouched, for plaa to
//! send them on the network as they are. On Linux the modes a camera
//! codes in are asked of its V4L2 driver; elsewhere none are known yet.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ffmpeg_next as ffmpeg;

use crate::capture::{Camera, device_input};

/// How long the camera may take to open.
const OPENING: Duration = Duration::from_secs(10);

/// How a camera codes its pictures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Coding {
    H264,
    Mjpeg,
}

impl Coding {
    /// The name FFmpeg's device input takes it by.
    fn input_format(self) -> &'static str {
        match self {
            Coding::H264 => "h264",
            Coding::Mjpeg => "mjpeg",
        }
    }
}

/// A size and rate a camera codes its pictures at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Mode {
    pub coding: Coding,
    pub width: u32,
    pub height: u32,
    /// Pictures a second, the most it sends at this size.
    pub rate: u32,
}

/// The modes `camera` codes its pictures in, H.264 or MJPEG, as its
/// driver lists them; none for a camera FFmpeg reads otherwise than
/// through V4L2.
pub fn modes(camera: &Camera) -> Vec<Mode> {
    #[cfg(target_os = "linux")]
    if camera.input == "v4l2" {
        return v4l2::modes(&camera.id);
    }
    let _ = camera;
    Vec::new()
}

/// A camera's coded pictures, each handed on as it comes. Dropping it
/// closes the camera.
pub struct CodedCamera {
    quit: Arc<AtomicBool>,
    ended: Arc<Mutex<Option<String>>>,
    thread: Option<JoinHandle<()>>,
}

impl CodedCamera {
    /// Opens `camera` in `mode`, handing each picture to `picture` with
    /// when it was read: an H.264 access unit in Annex B, or a whole JPEG.
    pub fn open(
        camera: &Camera,
        mode: Mode,
        mut picture: impl FnMut(Vec<u8>, Instant) + Send + 'static,
    ) -> Result<Self, String> {
        crate::init();
        let quit = Arc::new(AtomicBool::new(false));
        let ended = Arc::new(Mutex::new(None));
        let (ready, readied) = mpsc::channel();
        let thread = {
            let (camera, quit, ended) = (camera.clone(), quit.clone(), ended.clone());
            std::thread::Builder::new()
                .name("plaa-camera-coded".into())
                .spawn(move || match open(&camera, mode) {
                    Ok((mut input, index)) => {
                        let _ = ready.send(Ok(()));
                        for (stream, packet) in input.packets() {
                            if quit.load(Ordering::Relaxed) {
                                return;
                            }
                            if stream.index() != index {
                                continue;
                            }
                            if let Some(data) = packet.data() {
                                picture(data.to_vec(), Instant::now());
                            }
                        }
                        if !quit.load(Ordering::Relaxed) {
                            *ended.lock().unwrap_or_else(PoisonError::into_inner) =
                                Some("the camera stopped".to_owned());
                        }
                    }
                    Err(error) => {
                        let _ = ready.send(Err(error));
                    }
                })
                .map_err(|error| error.to_string())?
        };
        readied
            .recv_timeout(OPENING)
            .map_err(|_| "the camera did not open".to_owned())??;
        Ok(Self {
            quit,
            ended,
            thread: Some(thread),
        })
    }

    /// Why the camera stopped sending pictures, once it has.
    pub fn ended_because(&self) -> Option<String> {
        self.ended
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Drop for CodedCamera {
    fn drop(&mut self) {
        self.quit.store(true, Ordering::Relaxed);
        // A camera that stopped sending would keep its thread waiting: it
        // is left to end on its own after a second.
        let waited = Instant::now();
        while self
            .thread
            .as_ref()
            .is_some_and(|thread| !thread.is_finished())
            && waited.elapsed() < Duration::from_secs(1)
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        if let Some(thread) = self.thread.take()
            && thread.is_finished()
        {
            let _ = thread.join();
        }
    }
}

/// The camera's input opened in `mode`, and its stream of pictures.
fn open(camera: &Camera, mode: Mode) -> Result<(ffmpeg::format::context::Input, usize), String> {
    let format = device_input(&camera.input)
        .map(ffmpeg::Format::Input)
        .ok_or_else(|| format!("this FFmpeg has no {} input", camera.input))?;
    let mut options = ffmpeg::Dictionary::new();
    options.set("input_format", mode.coding.input_format());
    options.set("video_size", &format!("{}x{}", mode.width, mode.height));
    options.set("framerate", &mode.rate.to_string());
    let input = match ffmpeg::format::open_with(&camera.id, &format, options) {
        Ok(ffmpeg::format::context::Context::Input(input)) => input,
        Ok(_) => return Err("the camera is no input".to_owned()),
        Err(error) => return Err(error.to_string()),
    };
    let stream = input
        .streams()
        .best(ffmpeg::media::Type::Video)
        .ok_or("the camera sends no pictures")?;
    let wanted = match mode.coding {
        Coding::H264 => ffmpeg::codec::Id::H264,
        Coding::Mjpeg => ffmpeg::codec::Id::MJPEG,
    };
    if stream.parameters().id() != wanted {
        return Err(format!(
            "the camera sends {:?}, not {:?}",
            stream.parameters().id(),
            wanted
        ));
    }
    let index = stream.index();
    Ok((input, index))
}

/// What a V4L2 driver says of the modes its camera codes in.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
mod v4l2 {
    use std::fs::OpenOptions;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    use super::{Coding, Mode};

    const VIDEO_CAPTURE: u32 = 1;
    const DISCRETE: u32 = 1;
    const ENUM_FMT: libc::c_ulong = 0xc040_5602;
    const ENUM_FRAMESIZES: libc::c_ulong = 0xc02c_564a;
    const ENUM_FRAMEINTERVALS: libc::c_ulong = 0xc034_564b;

    const fn fourcc(code: &[u8; 4]) -> u32 {
        u32::from_le_bytes(*code)
    }

    #[repr(C)]
    #[derive(Default)]
    struct FormatDescription {
        index: u32,
        kind: u32,
        flags: u32,
        description: [u8; 32],
        pixel_format: u32,
        mbus_code: u32,
        reserved: [u32; 3],
    }

    #[repr(C)]
    #[derive(Default)]
    struct FrameSize {
        index: u32,
        pixel_format: u32,
        kind: u32,
        /// Width and height where discrete; else the smallest, largest
        /// and steps of each.
        sizes: [u32; 6],
        reserved: [u32; 2],
    }

    #[repr(C)]
    #[derive(Default)]
    struct FrameInterval {
        index: u32,
        pixel_format: u32,
        width: u32,
        height: u32,
        kind: u32,
        /// The interval as a fraction of a second where discrete; else
        /// the shortest, longest and step.
        fractions: [u32; 6],
        reserved: [u32; 2],
    }

    /// Asks `request` of the device into `value`: false once the driver
    /// has nothing more to list.
    fn ask<T>(fd: i32, request: libc::c_ulong, value: &mut T) -> bool {
        // SAFETY: each request's structure is laid out as the kernel's,
        // and lives for the call.
        unsafe { libc::ioctl(fd, request, value as *mut T) == 0 }
    }

    pub fn modes(device: &str) -> Vec<Mode> {
        let Ok(file) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(device)
        else {
            return Vec::new();
        };
        let fd = file.as_raw_fd();
        let mut modes = Vec::new();
        for index in 0.. {
            let mut format = FormatDescription {
                index,
                kind: VIDEO_CAPTURE,
                ..FormatDescription::default()
            };
            if !ask(fd, ENUM_FMT, &mut format) {
                break;
            }
            let coding = match format.pixel_format {
                code if code == fourcc(b"H264") => Coding::H264,
                code if code == fourcc(b"MJPG") => Coding::Mjpeg,
                _ => continue,
            };
            for size in 0.. {
                let mut frame_size = FrameSize {
                    index: size,
                    pixel_format: format.pixel_format,
                    ..FrameSize::default()
                };
                if !ask(fd, ENUM_FRAMESIZES, &mut frame_size) || frame_size.kind != DISCRETE {
                    break;
                }
                let [width, height, ..] = frame_size.sizes;
                let rate = fastest(fd, format.pixel_format, width, height);
                if rate > 0 {
                    modes.push(Mode {
                        coding,
                        width,
                        height,
                        rate,
                    });
                }
            }
        }
        modes
    }

    /// The most pictures a second the camera sends at a size.
    fn fastest(fd: i32, pixel_format: u32, width: u32, height: u32) -> u32 {
        let mut most = 0;
        for index in 0.. {
            let mut interval = FrameInterval {
                index,
                pixel_format,
                width,
                height,
                ..FrameInterval::default()
            };
            if !ask(fd, ENUM_FRAMEINTERVALS, &mut interval) {
                break;
            }
            let [numerator, denominator, ..] = interval.fractions;
            if let Some(rate) = denominator.checked_div(numerator) {
                most = most.max(rate);
            }
            if interval.kind != DISCRETE {
                break;
            }
        }
        most
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn structures_are_the_kernels_size() {
            // _IOWR's size field, bits 16 to 29 of each request.
            let size = |request: libc::c_ulong| ((request >> 16) & 0x3fff) as usize;
            assert_eq!(size(ENUM_FMT), size_of::<FormatDescription>());
            assert_eq!(size(ENUM_FRAMESIZES), size_of::<FrameSize>());
            assert_eq!(size(ENUM_FRAMEINTERVALS), size_of::<FrameInterval>());
        }
    }
}
