//! A camera's pictures as the camera codes them, H.264 or MJPEG, read
//! through FFmpeg's device input and handed on untouched, for plaa to
//! send them on the network as they are. On Linux the modes a camera
//! codes in are asked of its V4L2 driver; elsewhere none are known yet.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ffmpeg_next as ffmpeg;

use crate::capture::{Camera, Capture, device_input};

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
    /// when it was taken, as the camera stamped it, else read: an H.264
    /// access unit in Annex B, or a whole JPEG.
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
                        let mut stamps = crate::taken::Stamps::new(&camera.name);
                        for (stream, packet) in input.packets() {
                            if quit.load(Ordering::Relaxed) {
                                return;
                            }
                            if stream.index() != index {
                                continue;
                            }
                            if let Some(data) = packet.data() {
                                let taken = stamps.taken(packet.pts(), stream.time_base());
                                picture(data.to_vec(), taken);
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

/// The H.264 encoders tried for a camera whose own coding cannot go out
/// as it is, the quickest first: the Mac's own, then x264.
const LOW_DELAY_ENCODERS: &[&str] = if cfg!(target_os = "macos") {
    &["h264_videotoolbox", "libx264"]
} else {
    &["libx264"]
};

/// H.264 coded with little delay, in Annex B, as the Basic Video Profile
/// has it: Constrained Baseline at level 4.0 or lower, so no B pictures,
/// a key picture each second with its parameter sets before it, and
/// pictures scaled to one size as they come.
pub(crate) struct LowDelay {
    encoder: ffmpeg::encoder::Video,
    size: (u32, u32),
    scaler: Option<(
        (u32, u32, ffmpeg::format::Pixel),
        ffmpeg::software::scaling::Context,
    )>,
    scaled: ffmpeg::frame::Video,
    packet: ffmpeg::Packet,
    count: i64,
}

impl LowDelay {
    /// Opens the first encoder that opens, for pictures `size` big at
    /// `rate` a second and `bits` a second.
    pub(crate) fn open(size: (u32, u32), rate: u32, bits: usize) -> Result<Self, String> {
        crate::init();
        let rate = i32::try_from(rate.max(1)).unwrap_or(30);
        let mut last = "this FFmpeg has no H.264 encoder".to_owned();
        for name in LOW_DELAY_ENCODERS {
            let Some(codec) = ffmpeg::encoder::find_by_name(name) else {
                continue;
            };
            let mut encoder = ffmpeg::codec::Context::new_with_codec(codec)
                .encoder()
                .video()
                .map_err(|error| error.to_string())?;
            encoder.set_width(size.0);
            encoder.set_height(size.1);
            encoder.set_format(ffmpeg::format::Pixel::YUV420P);
            encoder.set_time_base(ffmpeg::Rational::new(1, rate));
            encoder.set_frame_rate(Some(ffmpeg::Rational::new(rate, 1)));
            encoder.set_aspect_ratio(ffmpeg::Rational::new(1, 1));
            encoder.set_bit_rate(bits);
            encoder.set_max_bit_rate(bits);
            encoder.set_max_b_frames(0);
            encoder.set_gop(rate.unsigned_abs());
            let mut options = ffmpeg::Dictionary::new();
            if *name == "libx264" {
                options.set("preset", "veryfast");
                options.set("tune", "zerolatency");
                options.set("profile", "baseline");
                options.set("level", "4.0");
                options.set("x264-params", "repeat-headers=1:annexb=1:scenecut=0");
            } else {
                options.set("realtime", "1");
                options.set("profile", "constrained_baseline");
            }
            match encoder.open_as_with(codec, options) {
                Ok(encoder) => {
                    return Ok(Self {
                        encoder,
                        size,
                        scaler: None,
                        scaled: ffmpeg::frame::Video::empty(),
                        packet: ffmpeg::Packet::empty(),
                        count: 0,
                    });
                }
                Err(error) => last = format!("{name}: {error}"),
            }
        }
        Err(last)
    }

    /// Codes `frame`, giving the access units it made, each with whether
    /// it holds a key picture.
    pub(crate) fn code(&mut self, frame: &ffmpeg::frame::Video) -> Vec<(Vec<u8>, bool)> {
        let shape = (frame.width(), frame.height(), frame.format());
        if self
            .scaler
            .as_ref()
            .is_none_or(|(built, _)| *built != shape)
        {
            let Ok(scaler) = ffmpeg::software::scaling::Context::get(
                shape.2,
                shape.0,
                shape.1,
                ffmpeg::format::Pixel::YUV420P,
                self.size.0,
                self.size.1,
                ffmpeg::software::scaling::Flags::BILINEAR,
            ) else {
                return Vec::new();
            };
            self.scaler = Some((shape, scaler));
            self.scaled = ffmpeg::frame::Video::empty();
        }
        let Some((_, scaler)) = &mut self.scaler else {
            return Vec::new();
        };
        if scaler.run(frame, &mut self.scaled).is_err() {
            return Vec::new();
        }
        self.scaled.set_pts(Some(self.count));
        self.count += 1;
        if self.encoder.send_frame(&self.scaled).is_err() {
            return Vec::new();
        }
        self.units()
    }

    /// The access units the encoder has ready, each with whether it holds
    /// a key picture.
    fn units(&mut self) -> Vec<(Vec<u8>, bool)> {
        let mut units = Vec::new();
        while self.encoder.receive_packet(&mut self.packet).is_ok() {
            if let Some(data) = self.packet.data() {
                units.push((data.to_vec(), self.packet.is_key()));
            }
        }
        units
    }

    /// Ends the coding, giving the access units the encoder still held:
    /// the Mac's VideoToolbox gives each picture back a few pictures
    /// late, x264 at once.
    #[cfg(test)]
    fn finish(&mut self) -> Vec<(Vec<u8>, bool)> {
        if self.encoder.send_eof().is_err() {
            return Vec::new();
        }
        self.units()
    }
}

/// A camera whose pictures plaa codes as H.264 itself, with little delay,
/// for one that codes none that can go out as they are: on a Mac through
/// AVFoundation and VideoToolbox, with no FFmpeg between them, else
/// through FFmpeg's input and encoder.
pub struct EncodedCamera {
    capture: Option<Capture>,
    frames: Option<Arc<crate::capture::Frames>>,
    quit: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    #[cfg(target_os = "macos")]
    _mac: Option<crate::capture::camera_avf::Encoding>,
}

impl EncodedCamera {
    /// Opens `camera`, handing `picture` each H.264 access unit in Annex
    /// B of its pictures scaled to `size`, at most `rate` a second at
    /// about `bits` a second, with when the picture was taken.
    pub fn open(
        camera: &Camera,
        size: (u32, u32),
        rate: u32,
        bits: usize,
        picture: impl FnMut(Vec<u8>, Instant) + Send + 'static,
    ) -> Result<Self, String> {
        Self::open_with(camera, size, rate, bits, picture, None)
    }

    /// As `open`, also handing `shown` each picture as the camera gives
    /// it, to show this side's own as it is: a Mac's camera does, through
    /// AVFoundation; elsewhere `shown` is never called.
    pub fn open_showing(
        camera: &Camera,
        size: (u32, u32),
        rate: u32,
        bits: usize,
        picture: impl FnMut(Vec<u8>, Instant) + Send + 'static,
        shown: impl FnMut(crate::VideoFrame) + Send + 'static,
    ) -> Result<Self, String> {
        Self::open_with(camera, size, rate, bits, picture, Some(Box::new(shown)))
    }

    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
    fn open_with(
        camera: &Camera,
        size: (u32, u32),
        rate: u32,
        bits: usize,
        picture: impl FnMut(Vec<u8>, Instant) + Send + 'static,
        shown: Option<Box<dyn FnMut(crate::VideoFrame) + Send>>,
    ) -> Result<Self, String> {
        let picture = Arc::new(Mutex::new(picture));
        #[cfg(target_os = "macos")]
        if camera.input == "avfoundation" {
            match crate::capture::camera_avf::Encoding::open(
                camera,
                size,
                rate,
                bits,
                to(&picture),
                shown,
            ) {
                Ok(mac) => {
                    return Ok(Self {
                        capture: None,
                        frames: None,
                        quit: Arc::new(AtomicBool::new(false)),
                        thread: None,
                        _mac: Some(mac),
                    });
                }
                Err(error) => eprintln!("plaa: {} through AVFoundation: {error}", camera.name),
            }
        }
        let mut picture = to(&picture);
        let capture = Capture::camera(camera)?;
        let frames = capture.frames();
        frames.start(Some(Duration::from_secs(1) / rate.max(1)));
        let quit = Arc::new(AtomicBool::new(false));
        let (ready, readied) = mpsc::channel();
        let thread = {
            let (frames, quit) = (frames.clone(), quit.clone());
            std::thread::Builder::new()
                .name("plaa-camera-coding".into())
                .spawn(move || {
                    let mut coder = match LowDelay::open(size, rate, bits) {
                        Ok(coder) => {
                            let _ = ready.send(Ok(()));
                            coder
                        }
                        Err(error) => {
                            let _ = ready.send(Err(error));
                            return;
                        }
                    };
                    while !quit.load(Ordering::Relaxed) {
                        for (at, frame) in frames.take(Duration::from_millis(100)) {
                            for (unit, _) in coder.code(&frame) {
                                picture(unit, at);
                            }
                        }
                    }
                })
                .map_err(|error| error.to_string())?
        };
        readied
            .recv_timeout(OPENING)
            .map_err(|_| "the encoder did not open".to_owned())??;
        Ok(Self {
            capture: Some(capture),
            frames: Some(frames),
            quit,
            thread: Some(thread),
            #[cfg(target_os = "macos")]
            _mac: None,
        })
    }

    /// Why the camera stopped sending pictures, once it has.
    pub fn ended_because(&self) -> Option<String> {
        self.capture.as_ref().and_then(Capture::ended_because)
    }
}

impl Drop for EncodedCamera {
    fn drop(&mut self) {
        self.quit.store(true, Ordering::Relaxed);
        if let Some(frames) = &self.frames {
            frames.end();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Hands each access unit to `picture`, which another may share.
fn to<P: FnMut(Vec<u8>, Instant) + Send + 'static>(
    picture: &Arc<Mutex<P>>,
) -> impl FnMut(Vec<u8>, Instant) + Send + 'static {
    let picture = picture.clone();
    move |data, at| (picture.lock().unwrap_or_else(PoisonError::into_inner))(data, at)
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A grey picture `width` by `height`, its brightness `level`.
    fn grey(width: u32, height: u32, level: u8) -> ffmpeg::frame::Video {
        let mut frame = ffmpeg::frame::Video::new(ffmpeg::format::Pixel::YUV420P, width, height);
        for plane in 0..3 {
            let value = if plane == 0 { level } else { 128 };
            frame.data_mut(plane).fill(value);
        }
        frame
    }

    #[test]
    fn a_camera_coded_here_starts_with_a_key_and_its_parameter_sets() {
        crate::init();
        let mut coder = match LowDelay::open((320, 240), 30, 1_000_000) {
            Ok(coder) => coder,
            Err(error) => {
                eprintln!("no H.264 encoder here to test with: {error}");
                return;
            }
        };
        // Pictures before and after a second, a key picture each second.
        let mut units: Vec<(Vec<u8>, bool)> = (0..45)
            .flat_map(|count| coder.code(&grey(640, 480, (count * 5) as u8)))
            .collect();
        units.extend(coder.finish());
        // Each picture comes out, one access unit each.
        assert_eq!(units.len(), 45);
        let (first, key) = &units[0];
        assert!(key);
        assert!(first.starts_with(&[0, 0, 0, 1]) || first.starts_with(&[0, 0, 1]));
        let nal_types = |unit: &[u8]| -> Vec<u8> {
            unit.windows(4)
                .filter(|window| window[..3] == [0, 0, 1])
                .map(|window| window[3] & 0x1f)
                .collect()
        };
        assert!(
            nal_types(first).contains(&7),
            "SPS before the first picture"
        );
        // Constrained Baseline at level 4.0 or lower.
        let sps = crate::h264::sps(first).expect("an SPS");
        assert!(sps.basic_video(), "{sps:?}");
        // The next key picture, about a second on, has them again.
        let again = units
            .iter()
            .skip(1)
            .find(|(_, key)| *key)
            .expect("a second key picture");
        assert!(nal_types(&again.0).contains(&7));
    }
}
