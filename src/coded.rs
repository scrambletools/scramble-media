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
    /// Uncompressed, 8-bit 4:2:2 with each two pixels' samples in the order Cb Y0 Cr Y1, in
    /// BT.709 at video range: the Basic Video Profile's raw video. Only [`EncodedCamera`] makes it.
    Raw,
}

impl Coding {
    /// The name FFmpeg's device input takes it by.
    fn input_format(self) -> &'static str {
        match self {
            Coding::H264 => "h264",
            Coding::Mjpeg => "mjpeg",
            Coding::Raw => "rawvideo",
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

/// The most octets of pictures a second a camera's coding sends: what a
/// call's AVB stream carries in its reservation, one AVTP frame of 1500
/// octets each Class B interval, 4000 a second, less their headers, as
/// the Basic Video Profile reserves it.
const MOST_A_SECOND: usize = 5_850_000;

/// The most octets a picture may take at `rate` pictures a second, so
/// that it leaves within its own picture's time: 195,000 at 30.
pub(crate) fn most_a_picture(rate: u32) -> usize {
    MOST_A_SECOND / usize::try_from(rate.max(1)).unwrap_or(1)
}

/// The H.264 encoders tried for a camera whose own coding cannot go out
/// as it is, the quickest first: the Mac's own, then x264.
const LOW_DELAY_ENCODERS: &[&str] = if cfg!(target_vendor = "apple") {
    &["h264_videotoolbox", "libx264"]
} else {
    &["libx264"]
};

/// Pictures coded with little delay as the Basic Video Profile has them,
/// each scaled to one size as it comes, its shape kept, with black bars
/// at the sides or above and below where its shape is another: H.264 in
/// Annex B, Constrained Baseline at level 4.0 or lower, so no B pictures,
/// with a key picture each second and its parameter sets before it; or
/// MJPEG, baseline JPEGs in 4:2:0, in BT.601 at full range as JFIF has
/// it, with JPEG's suggested Huffman tables, as RFC 2435 carries them.
/// No picture takes more than [`most_a_picture`]. Or raw pictures, with
/// no encoder: each the lines of [`Coding::Raw`].
pub(crate) struct LowDelay {
    /// None for raw pictures.
    encoder: Option<ffmpeg::encoder::Video>,
    size: (u32, u32),
    /// The pixel format the encoder takes, which pictures are scaled to.
    pixel: ffmpeg::format::Pixel,
    /// The scaler for pictures of a shape, and where in the size they go.
    scaler: Option<(Shape, Place, ffmpeg::software::scaling::Context)>,
    scaled: ffmpeg::frame::Video,
    /// The whole picture, black bars and all, where the scaled picture
    /// does not fill it.
    boxed: Option<ffmpeg::frame::Video>,
    packet: ffmpeg::Packet,
    count: i64,
    /// When the last key picture was coded, for the next a second after.
    last_key: Option<Instant>,
    /// A frame period, by which the next key picture comes early so that
    /// none comes more than a second after the last.
    frame: Duration,
    /// The most a picture may take; one larger is left out, which costs a
    /// JPEG only that picture while the rate control comes down to it,
    /// and H.264 the pictures after it until a key picture.
    most: Option<usize>,
    /// An H.264 picture was left out, so those after it are too, until a
    /// key picture.
    broken: bool,
}

/// The longest between two key pictures, however few pictures come.
const KEY_EVERY: Duration = Duration::from_secs(1);

/// A picture's size, pixel format, YCbCr matrix and range.
type Shape = (
    u32,
    u32,
    ffmpeg::format::Pixel,
    ffmpeg::color::Space,
    ffmpeg::color::Range,
);

/// Where a picture goes in a larger one: left, top, width and height.
type Place = (u32, u32, u32, u32);

/// Where a picture `shape` big goes in one `size` big: as large as fits,
/// its shape kept, in the middle, with bars at the sides or above and
/// below. One within a hundredth of the size's shape fills it. Every
/// edge is on an even pixel, as 4:2:0's colour has them.
fn fitted(shape: (u32, u32), size: (u32, u32)) -> Place {
    let (width, height) = (u64::from(shape.0.max(1)), u64::from(shape.1.max(1)));
    let (most_width, most_height) = (u64::from(size.0), u64::from(size.1));
    let even = |value: u64| u32::try_from(value & !1).unwrap_or(0).max(2);
    let (fit_width, fit_height) = if width * most_height < most_width * height {
        // Narrower: bars at the sides.
        ((most_height * width + height / 2) / height, most_height)
    } else {
        // Wider: bars above and below.
        (most_width, (most_width * height + width / 2) / width)
    };
    if fit_width * 100 >= most_width * 99 && fit_height * 100 >= most_height * 99 {
        return (0, 0, size.0, size.1);
    }
    let (fit_width, fit_height) = (even(fit_width), even(fit_height));
    let left = (size.0.saturating_sub(fit_width) / 2) & !1;
    let top = (size.1.saturating_sub(fit_height) / 2) & !1;
    (left, top, fit_width, fit_height)
}

/// A black picture `size` big in `pixel`, planar YCbCr: black at video
/// range, or at full range for the JPEG formats.
fn black(pixel: ffmpeg::format::Pixel, size: (u32, u32)) -> ffmpeg::frame::Video {
    let mut frame = ffmpeg::frame::Video::new(pixel, size.0, size.1);
    let luma = if pixel == ffmpeg::format::Pixel::YUVJ420P {
        0
    } else {
        16
    };
    for plane in 0..3 {
        frame
            .data_mut(plane)
            .fill(if plane == 0 { luma } else { 128 });
    }
    frame
}

/// Copies `picture`, 4:2:0 or 4:2:2, into `into` of the same format with
/// its top left at `left`, `top`, both even.
fn place_into(
    picture: &ffmpeg::frame::Video,
    into: &mut ffmpeg::frame::Video,
    left: u32,
    top: u32,
) {
    for plane in 0..3 {
        let across = u32::from(plane > 0);
        // 4:2:0's colour has half the lines, 4:2:2's all of them.
        let down = u32::from(plane > 0 && into.plane_height(plane) < into.height());
        let (left, top) = ((left >> across) as usize, (top >> down) as usize);
        let (width, height) = (
            picture.plane_width(plane) as usize,
            picture.plane_height(plane) as usize,
        );
        let (from_stride, to_stride) = (picture.stride(plane), into.stride(plane));
        let from = picture.data(plane);
        let to = into.data_mut(plane);
        for row in 0..height {
            let at = (top + row) * to_stride + left;
            let (Some(to), Some(from)) = (
                to.get_mut(at..at + width),
                from.get(row * from_stride..row * from_stride + width),
            ) else {
                break;
            };
            to.copy_from_slice(from);
        }
    }
}

impl LowDelay {
    /// Opens the first encoder of `coding` that opens, for pictures `size`
    /// big at `rate` a second and `bits` a second; raw pictures need none.
    pub(crate) fn open(
        coding: Coding,
        size: (u32, u32),
        rate: u32,
        bits: usize,
    ) -> Result<Self, String> {
        crate::init();
        let rate = i32::try_from(rate.max(1)).unwrap_or(30);
        let (names, pixel) = match coding {
            Coding::H264 => (LOW_DELAY_ENCODERS, ffmpeg::format::Pixel::YUV420P),
            // JFIF's full range, which JPEG decoders take.
            Coding::Mjpeg => (&["mjpeg"][..], ffmpeg::format::Pixel::YUVJ420P),
            // Scaled into planes, which its lines are made from.
            Coding::Raw => {
                return Ok(Self {
                    encoder: None,
                    size,
                    pixel: ffmpeg::format::Pixel::YUV422P,
                    scaler: None,
                    scaled: ffmpeg::frame::Video::empty(),
                    boxed: None,
                    packet: ffmpeg::Packet::empty(),
                    count: 0,
                    last_key: None,
                    frame: Duration::ZERO,
                    most: None,
                    broken: false,
                });
            }
        };
        let mut last = format!("this FFmpeg has no {coding:?} encoder");
        for name in names {
            let Some(codec) = ffmpeg::encoder::find_by_name(name) else {
                continue;
            };
            let mut encoder = ffmpeg::codec::Context::new_with_codec(codec)
                .encoder()
                .video()
                .map_err(|error| error.to_string())?;
            encoder.set_width(size.0);
            encoder.set_height(size.1);
            encoder.set_format(pixel);
            encoder.set_time_base(ffmpeg::Rational::new(1, rate));
            encoder.set_frame_rate(Some(ffmpeg::Rational::new(rate, 1)));
            encoder.set_aspect_ratio(ffmpeg::Rational::new(1, 1));
            // No more on average than the reservation carries.
            let bits = bits.min(MOST_A_SECOND * 8);
            encoder.set_bit_rate(bits);
            encoder.set_max_b_frames(0);
            encoder.set_gop(rate.unsigned_abs());
            // H.264 says its pictures' colours, BT.709's at video range,
            // as [`Self::prepare`] makes them; a JPEG's are JFIF's.
            if coding == Coding::H264 {
                encoder.set_colorspace(ffmpeg::color::Space::BT709);
                encoder.set_color_range(ffmpeg::color::Range::MPEG);
                encoder.set_color_primaries(ffmpeg::color::Primaries::BT709);
                encoder.set_color_transfer_characteristic(
                    ffmpeg::color::TransferCharacteristic::BT709,
                );
            }
            let mut options = ffmpeg::Dictionary::new();
            // A buffer of a picture's most, so that no picture takes more.
            let most_bits = most_a_picture(rate.unsigned_abs()) * 8;
            match *name {
                "libx264" => {
                    encoder.set_max_bit_rate(bits);
                    options.set("bufsize", &most_bits.to_string());
                    options.set("preset", "veryfast");
                    options.set("tune", "zerolatency");
                    options.set("profile", "baseline");
                    // The level the pictures and their bits need, at most 4.0.
                    let level =
                        crate::h264::level_for_bits(size.0, size.1, rate.unsigned_abs(), bits)
                            .min(40);
                    options.set("level", &format!("{}.{}", level / 10, level % 10));
                    options.set("x264-params", "repeat-headers=1:annexb=1:scenecut=0");
                }
                "h264_videotoolbox" => {
                    encoder.set_max_bit_rate(bits);
                    options.set("realtime", "1");
                    options.set("profile", "constrained_baseline");
                }
                // JPEG's suggested tables, which a listener puts back, not
                // tables of its own; FFmpeg's JPEG encoder keeps to a most
                // bits a second only with a buffer, here a picture's most.
                _ => {
                    options.set("huffman", "default");
                    // Coarser than JPEG's usual most, 31, where a busy picture needs it to fit; its tables stay 8-bit.
                    options.set("qmax", "69");
                    // Its rate control keeps to the most in lambda, 118 to a step.
                    options.set("lmax", &(69 * 118).to_string());
                    options.set(
                        "maxrate",
                        &(most_bits * rate.unsigned_abs() as usize).to_string(),
                    );
                    options.set("bufsize", &most_bits.to_string());
                }
            }
            match encoder.open_as_with(codec, options) {
                Ok(encoder) => {
                    return Ok(Self {
                        encoder: Some(encoder),
                        size,
                        pixel,
                        scaler: None,
                        scaled: ffmpeg::frame::Video::empty(),
                        boxed: None,
                        packet: ffmpeg::Packet::empty(),
                        count: 0,
                        last_key: None,
                        frame: Duration::from_secs(1) / rate.unsigned_abs(),
                        most: Some(most_a_picture(rate.unsigned_abs())),
                        broken: false,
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
        if self.prepare(frame).is_none() {
            return Vec::new();
        }
        let picture = self.boxed.as_mut().unwrap_or(&mut self.scaled);
        let Some(encoder) = self.encoder.as_mut() else {
            return vec![(uyvy(picture), true)];
        };
        picture.set_pts(Some(self.count));
        self.count += 1;
        // A key picture a frame short of a second after the last, where the encoder's own count of pictures would wait longer.
        let now = Instant::now();
        let key = self
            .last_key
            .is_none_or(|last| now.duration_since(last) + self.frame >= KEY_EVERY);
        if key {
            self.last_key = Some(now);
        }
        picture.set_kind(if key {
            ffmpeg::picture::Type::I
        } else {
            ffmpeg::picture::Type::None
        });
        if encoder.send_frame(picture).is_err() {
            return Vec::new();
        }
        self.units()
    }

    /// Makes `frame` into the picture the encoder takes, [`Self::prepared`]:
    /// scaled into its size, its shape kept, in its pixel format and its
    /// colours: BT.601's matrix at full range for JPEG, as JFIF has it, and
    /// BT.709's at video range for H.264, as its stream says, and for raw
    /// pictures, as Basic Video has them.
    fn prepare(&mut self, frame: &ffmpeg::frame::Video) -> Option<()> {
        use ffmpeg::color::{Range, Space};
        use ffmpeg::format::Pixel;
        let shape = (
            frame.width(),
            frame.height(),
            frame.format(),
            frame.color_space(),
            frame.color_range(),
        );
        if self
            .scaler
            .as_ref()
            .is_none_or(|(built, ..)| *built != shape)
        {
            let place = fitted((shape.0, shape.1), self.size);
            let mut scaler = ffmpeg::software::scaling::Context::get(
                shape.2,
                shape.0,
                shape.1,
                self.pixel,
                place.2,
                place.3,
                ffmpeg::software::scaling::Flags::BILINEAR,
            )
            .ok()?;
            // A picture not said to be BT.709 is taken as BT.601, as JPEG
            // cameras give them.
            let from = crate::ffi::Matrix {
                bt709: shape.3 == Space::BT709,
                full: shape.4 == Range::JPEG
                    || matches!(shape.2, Pixel::YUVJ420P | Pixel::YUVJ422P | Pixel::YUVJ444P),
            };
            let jpeg = self.pixel == Pixel::YUVJ420P;
            let to = crate::ffi::Matrix {
                bt709: !jpeg,
                full: jpeg,
            };
            if !crate::ffi::set_matrices(&mut scaler, from, to) {
                eprintln!("plaa: FFmpeg would not turn {from:?} into {to:?}");
            }
            let (pixel, size) = (self.pixel, self.size);
            self.boxed = (place != (0, 0, size.0, size.1)).then(|| black(pixel, size));
            self.scaler = Some((shape, place, scaler));
            self.scaled = ffmpeg::frame::Video::empty();
        }
        let (_, place, scaler) = self.scaler.as_mut()?;
        scaler.run(frame, &mut self.scaled).ok()?;
        if let Some(boxed) = &mut self.boxed {
            place_into(&self.scaled, boxed, place.0, place.1);
        }
        Some(())
    }

    /// The picture last made for the encoder.
    #[cfg(test)]
    fn prepared(&self) -> &ffmpeg::frame::Video {
        self.boxed.as_ref().unwrap_or(&self.scaled)
    }

    /// The access units the encoder has ready, each with whether it holds
    /// a key picture; none larger than [`Self::most`], and after an H.264
    /// one that was, none until a key picture, which the next picture is
    /// made.
    fn units(&mut self) -> Vec<(Vec<u8>, bool)> {
        let mut units = Vec::new();
        let Some(encoder) = self.encoder.as_mut() else {
            return units;
        };
        while encoder.receive_packet(&mut self.packet).is_ok() {
            let Some(data) = self.packet.data() else {
                continue;
            };
            let key = self.packet.is_key();
            // Over its share of the reservation, it would run into the next picture's time (BV-14).
            if self.most.is_some_and(|most| data.len() > most) {
                self.broken = true;
                self.last_key = None;
                continue;
            }
            if self.broken && !key {
                continue;
            }
            self.broken = false;
            units.push((data.to_vec(), key));
        }
        units
    }

    /// Ends the coding, giving the access units the encoder still held:
    /// the Mac's VideoToolbox gives each picture back a few pictures
    /// late, x264 at once.
    #[cfg(test)]
    fn finish(&mut self) -> Vec<(Vec<u8>, bool)> {
        if self
            .encoder
            .as_mut()
            .is_none_or(|encoder| encoder.send_eof().is_err())
        {
            return Vec::new();
        }
        self.units()
    }
}

/// `picture`, planar 4:2:2 of an even width, as the lines of [`Coding::Raw`]: Cb Y0 Cr Y1 for
/// each two pixels, with nothing between the lines.
fn uyvy(picture: &ffmpeg::frame::Video) -> Vec<u8> {
    let (width, height) = (picture.width() as usize, picture.height() as usize);
    let row = |plane: usize, line: usize, length: usize| {
        let start = line * picture.stride(plane);
        picture
            .data(plane)
            .get(start..start + length)
            .unwrap_or(&[])
    };
    let mut lines = Vec::with_capacity(width * height * 2);
    for line in 0..height {
        let (luma, blue, red) = (
            row(0, line, width),
            row(1, line, width / 2),
            row(2, line, width / 2),
        );
        for (([left, right], blue), red) in luma.as_chunks::<2>().0.iter().zip(blue).zip(red) {
            lines.extend_from_slice(&[*blue, *left, *red, *right]);
        }
    }
    lines
}

/// The first picture FFmpeg's H.264 decoder makes of `units`, Annex B
/// access units, with the colours their stream says.
#[cfg(test)]
pub(crate) fn first_decoded(units: &[Vec<u8>]) -> Option<ffmpeg::frame::Video> {
    crate::init();
    let codec = ffmpeg::decoder::find(ffmpeg::codec::Id::H264)?;
    let mut decoder = ffmpeg::codec::Context::new_with_codec(codec)
        .decoder()
        .video()
        .ok()?;
    let mut picture = ffmpeg::frame::Video::empty();
    for unit in units {
        decoder.send_packet(&ffmpeg::Packet::copy(unit)).ok()?;
        if decoder.receive_frame(&mut picture).is_ok() {
            return Some(picture);
        }
    }
    decoder.send_eof().ok()?;
    decoder.receive_frame(&mut picture).ok().map(|()| picture)
}

/// A camera whose pictures plaa codes itself, with little delay, as
/// H.264 or MJPEG, for one whose own coding cannot go out as it is: on a
/// Mac through AVFoundation, H.264 by VideoToolbox with no FFmpeg between
/// them, else through FFmpeg's input and encoders.
pub struct EncodedCamera {
    capture: Option<Capture>,
    frames: Option<Arc<crate::capture::Frames>>,
    quit: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    #[cfg(target_vendor = "apple")]
    _mac: Option<crate::capture::camera_avf::Encoding>,
}

impl EncodedCamera {
    /// Opens `camera`, handing `picture` each of its pictures coded in
    /// `coding`, an H.264 access unit in Annex B, a whole JPEG or a raw
    /// picture's lines, scaled to `size`, at most `rate` a second at about
    /// `bits` a second, which raw pictures pass over, with when the
    /// picture was taken.
    pub fn open(
        camera: &Camera,
        coding: Coding,
        size: (u32, u32),
        rate: u32,
        bits: usize,
        picture: impl FnMut(Vec<u8>, Instant) + Send + 'static,
    ) -> Result<Self, String> {
        Self::open_with(camera, coding, size, rate, bits, picture, None)
    }

    /// As `open`, also handing `shown` each picture as the camera gives
    /// it, to show this side's own as it is: a Mac's camera does, through
    /// AVFoundation; elsewhere `shown` is never called.
    pub fn open_showing(
        camera: &Camera,
        coding: Coding,
        size: (u32, u32),
        rate: u32,
        bits: usize,
        picture: impl FnMut(Vec<u8>, Instant) + Send + 'static,
        shown: impl FnMut(crate::VideoFrame) + Send + 'static,
    ) -> Result<Self, String> {
        Self::open_with(
            camera,
            coding,
            size,
            rate,
            bits,
            picture,
            Some(Box::new(shown)),
        )
    }

    #[cfg_attr(not(target_vendor = "apple"), allow(unused_variables))]
    fn open_with(
        camera: &Camera,
        coding: Coding,
        size: (u32, u32),
        rate: u32,
        bits: usize,
        picture: impl FnMut(Vec<u8>, Instant) + Send + 'static,
        shown: Option<Box<dyn FnMut(crate::VideoFrame) + Send>>,
    ) -> Result<Self, String> {
        let picture = Arc::new(Mutex::new(picture));
        #[cfg(target_vendor = "apple")]
        if camera.input == "avfoundation" {
            match crate::capture::camera_avf::Encoding::open(
                camera,
                coding,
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
                    let mut coder = match LowDelay::open(coding, size, rate, bits) {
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
            #[cfg(target_vendor = "apple")]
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
    if mode.coding == Coding::Raw {
        return Err("raw pictures are made by EncodedCamera".to_owned());
    }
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
        Coding::Raw => ffmpeg::codec::Id::RAWVIDEO,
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
        let mut coder = match LowDelay::open(Coding::H264, (320, 240), 30, 1_000_000) {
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
        // Constrained Baseline at level 4.0 or lower, and no higher than the pictures and bits need.
        let sps = crate::h264::sps(first).expect("an SPS");
        assert!(sps.basic_video(), "{sps:?}");
        if coder
            .encoder
            .as_ref()
            .and_then(|encoder| encoder.codec())
            .is_some_and(|codec| codec.name() == "libx264")
        {
            assert!(
                sps.level <= crate::h264::level_for_bits(320, 240, 30, 1_000_000),
                "{sps:?}"
            );
        }
        // The next key picture, about a second on, has them again.
        let again = units
            .iter()
            .skip(1)
            .find(|(_, key)| *key)
            .expect("a second key picture");
        assert!(nal_types(&again.0).contains(&7));
    }

    /// A picture `width` by `height` of noise from `seed`; at 1280 by 720 it codes as large as pictures get.
    fn noise(seed: u64, width: u32, height: u32) -> ffmpeg::frame::Video {
        let mut frame = ffmpeg::frame::Video::new(ffmpeg::format::Pixel::YUV420P, width, height);
        let mut state = seed | 1;
        for plane in 0..3 {
            for sample in frame.data_mut(plane) {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                *sample = 16 + (state % 220) as u8;
            }
        }
        frame
    }

    #[test]
    fn no_picture_takes_more_than_the_reservation_carries() {
        crate::init();
        let most = most_a_picture(30);
        assert_eq!(most, 195_000);
        // At the bits a call codes them in: JPEGs of noise, as large as pictures get, of which
        // those still too large are left out; H.264 of noise scaled up four times, as busy as a
        // camera's pictures get, as noise itself is larger than its coarsest step makes fit.
        for (coding, bits, made) in [
            (Coding::Mjpeg, 20_000_000, (1280, 720)),
            (Coding::H264, 4_000_000, (320, 180)),
        ] {
            let mut coder = match LowDelay::open(coding, (1280, 720), 30, bits) {
                Ok(coder) => coder,
                Err(error) => {
                    eprintln!("no {coding:?} encoder here to test with: {error}");
                    continue;
                }
            };
            let mut units: Vec<(Vec<u8>, bool)> = (0..20)
                .flat_map(|seed| coder.code(&noise(seed + 1, made.0, made.1)))
                .collect();
            units.extend(coder.finish());
            assert!(!units.is_empty(), "{coding:?} coded nothing");
            let largest = units.iter().map(|(unit, _)| unit.len()).max().unwrap_or(0);
            assert!(
                largest <= most,
                "{coding:?}: a picture of {largest} octets, past {most}"
            );
        }
    }

    #[test]
    fn an_h264_picture_too_large_is_left_out_and_the_next_is_a_key() {
        crate::init();
        let open = || LowDelay::open(Coding::H264, (1280, 720), 30, 4_000_000);
        let flat = || black(ffmpeg::format::Pixel::YUV420P, (320, 180));
        let Ok(mut plain) = open() else {
            eprintln!("no H.264 encoder here to test with");
            return;
        };
        let mut plain_units = plain.code(&flat());
        plain_units.extend(plain.finish());
        let key_size = plain_units.first().map_or(0, |(unit, _)| unit.len());
        assert!(key_size > 0, "a plain picture coded nothing");
        // Noise then plain pictures a frame apart, as a camera gives them, so that VideoToolbox, which gives each back late, hands some over before the next comes.
        let run = |most: Option<usize>| {
            let mut coder = open().expect("it opened before");
            coder.most = most;
            let start = Instant::now();
            let mut steps = vec![coder.code(&noise(1, 320, 180))];
            for _ in 0..10 {
                std::thread::sleep(coder.frame);
                steps.push(coder.code(&flat()));
            }
            steps.push(coder.finish());
            let sizes: Vec<Vec<(usize, bool)>> = steps
                .iter()
                .map(|step| step.iter().map(|(unit, key)| (unit.len(), *key)).collect())
                .collect();
            // The first key picture, and one for each second it took.
            let keys = 1 + (start.elapsed() + coder.frame).as_secs() as usize;
            (steps.concat(), sizes, keys)
        };
        // With no most, the encoder makes no key picture of its own after the first.
        let (control, control_sizes, keys) = run(None);
        assert!(
            (1..=keys).contains(&control.iter().filter(|(_, key)| *key).count()),
            "{control_sizes:?}"
        );
        // Room for a plain key picture, not for one of noise: the noise goes, and the pictures
        // the encoder held until then, and the next picture coded is a key.
        let most = key_size * 4;
        let (units, sizes, _) = run(Some(most));
        assert!(
            units.first().is_some_and(|(_, key)| *key),
            "the next picture went as no key: {sizes:?}"
        );
        assert!(units.len() >= 5, "{sizes:?}");
        assert!(units.iter().all(|(unit, _)| unit.len() <= most));
    }

    #[test]
    fn pictures_of_another_shape_keep_it_between_black_bars() {
        // 4:3 in 720p: bars at the sides.
        assert_eq!(fitted((640, 480), (1280, 720)), (160, 0, 960, 720));
        // 16:9 at any size fills it.
        assert_eq!(fitted((1920, 1080), (1280, 720)), (0, 0, 1280, 720));
        // Within a hundredth of it too: 1920x1088 as H.264 codes 1080p.
        assert_eq!(fitted((1920, 1088), (1280, 720)), (0, 0, 1280, 720));
        // Wider: bars above and below.
        assert_eq!(fitted((2560, 1080), (1280, 720)), (0, 90, 1280, 540));
        // Edges on even pixels.
        let (left, top, width, height) = fitted((1000, 1000), (1280, 720));
        assert_eq!((left % 2, top % 2, width % 2, height % 2), (0, 0, 0, 0));
        assert_eq!((left, width, height), (280, 720, 720));
    }

    /// The Y, Cb and Cr of `frame`'s plane samples at `x`, `y`, 4:2:0.
    fn sample(frame: &ffmpeg::frame::Video, x: usize, y: usize) -> (u8, u8, u8) {
        let at = |plane: usize, x: usize, y: usize| frame.data(plane)[y * frame.stride(plane) + x];
        (at(0, x, y), at(1, x / 2, y / 2), at(2, x / 2, y / 2))
    }

    #[test]
    fn a_4_3_camera_goes_into_720p_between_bars_at_the_sides() {
        crate::init();
        let Ok(mut coder) = LowDelay::open(Coding::Mjpeg, (1280, 720), 30, 20_000_000) else {
            eprintln!("no JPEG encoder here to test with");
            return;
        };
        coder.prepare(&grey(640, 480, 200)).expect("a picture");
        let picture = coder.prepared();
        assert_eq!((picture.width(), picture.height()), (1280, 720));
        // Black at full range in the bars, the picture between them.
        assert_eq!(sample(picture, 40, 360), (0, 128, 128));
        assert_eq!(sample(picture, 1240, 360), (0, 128, 128));
        let (luma, blue, red) = sample(picture, 640, 360);
        assert!(luma > 200 && (126..=130).contains(&blue) && (126..=130).contains(&red));
        // H.264 has video range's black.
        let Ok(mut coder) = LowDelay::open(Coding::H264, (1280, 720), 30, 4_000_000) else {
            return;
        };
        coder.prepare(&grey(640, 480, 200)).expect("a picture");
        assert_eq!(sample(coder.prepared(), 40, 360), (16, 128, 128));
    }

    #[test]
    fn jpegs_are_bt_601_from_a_bt_709_camera() {
        crate::init();
        let Ok(mut coder) = LowDelay::open(Coding::Mjpeg, (1280, 720), 30, 20_000_000) else {
            eprintln!("no JPEG encoder here to test with");
            return;
        };
        // Pure red, as BT.709 at video range has it, and as a camera
        // marks it.
        let mut red = ffmpeg::frame::Video::new(ffmpeg::format::Pixel::YUV420P, 1280, 720);
        for (plane, value) in [(0, 63), (1, 102), (2, 240)] {
            red.data_mut(plane).fill(value);
        }
        red.set_color_space(ffmpeg::color::Space::BT709);
        red.set_color_range(ffmpeg::color::Range::MPEG);
        coder.prepare(&red).expect("a picture");
        // Pure red in JPEG's BT.601 at full range is 76, 85, 255; BT.709's
        // numbers at full range alone would give 55, 98, 255.
        let (luma, blue, red) = sample(coder.prepared(), 640, 360);
        assert!(luma.abs_diff(76) <= 3, "Y {luma}");
        assert!(blue.abs_diff(85) <= 3, "Cb {blue}");
        assert!(red >= 250, "Cr {red}");
    }

    #[test]
    fn h264_coded_here_says_bt_709_and_is_made_so_from_a_jpeg_camera() {
        use ffmpeg::color::{Primaries, Range, Space, TransferCharacteristic};
        crate::init();
        let mut coder = match LowDelay::open(Coding::H264, (1280, 720), 30, 4_000_000) {
            Ok(coder) => coder,
            Err(error) => {
                eprintln!("no H.264 encoder here to test with: {error}");
                return;
            }
        };
        // Pure red from a JPEG camera: BT.601 at full range, its matrix
        // unsaid.
        let mut red = ffmpeg::frame::Video::new(ffmpeg::format::Pixel::YUVJ420P, 1280, 720);
        for (plane, value) in [(0, 76), (1, 85), (2, 255)] {
            red.data_mut(plane).fill(value);
        }
        coder.prepare(&red).expect("a picture");
        // Pure red in BT.709 at video range is 63, 102, 240; BT.601's
        // numbers at video range alone would give 81, 90, 240.
        let (luma, blue, crimson) = sample(coder.prepared(), 640, 360);
        assert!(luma.abs_diff(63) <= 3, "Y {luma}");
        assert!(blue.abs_diff(102) <= 3, "Cb {blue}");
        assert!(crimson.abs_diff(240) <= 3, "Cr {crimson}");
        let mut units: Vec<Vec<u8>> = (0..3)
            .flat_map(|_| coder.code(&red))
            .map(|(unit, _)| unit)
            .collect();
        units.extend(coder.finish().into_iter().map(|(unit, _)| unit));
        let picture = first_decoded(&units).expect("a decoded picture");
        assert_eq!(picture.color_space(), Space::BT709);
        assert_eq!(picture.color_range(), Range::MPEG);
        assert_eq!(picture.color_primaries(), Primaries::BT709);
        assert_eq!(
            picture.color_transfer_characteristic(),
            TransferCharacteristic::BT709
        );
    }

    /// The segments of `jpeg` before its scan, each with its marker.
    fn segments(jpeg: &[u8]) -> Vec<(u8, &[u8])> {
        let mut segments = Vec::new();
        let mut at = 2;
        while at + 4 <= jpeg.len() && jpeg[at] == 0xff {
            let marker = jpeg[at + 1];
            let length = usize::from(u16::from_be_bytes([jpeg[at + 2], jpeg[at + 3]]));
            let Some(body) = jpeg.get(at + 4..at + 2 + length) else {
                break;
            };
            segments.push((marker, body));
            if marker == 0xda {
                break;
            }
            at += 2 + length;
        }
        segments
    }

    #[test]
    fn jpegs_coded_here_are_what_rfc_2435_carries() {
        crate::init();
        let mut coder = match LowDelay::open(Coding::Mjpeg, (1280, 720), 30, 20_000_000) {
            Ok(coder) => coder,
            Err(error) => {
                eprintln!("no JPEG encoder here to test with: {error}");
                return;
            }
        };
        let jpegs: Vec<(Vec<u8>, bool)> = (0..3)
            .flat_map(|count| coder.code(&grey(640, 480, 60 + count * 40)))
            .collect();
        // Each picture comes out at once, whole and on its own.
        assert_eq!(jpegs.len(), 3);
        for (jpeg, key) in &jpegs {
            assert!(key);
            assert!(jpeg.starts_with(&[0xff, 0xd8]) && jpeg.ends_with(&[0xff, 0xd9]));
            let segments = segments(jpeg);
            // Baseline, 1280x720, Y two by two and Cb and Cr one by one:
            // RFC 2435's type 1.
            let (_, frame) = segments
                .iter()
                .find(|(marker, _)| *marker == 0xc0)
                .expect("a baseline frame header");
            assert_eq!(&frame[..6], &[8, 0x02, 0xd0, 0x05, 0x00, 3]);
            assert_eq!((frame[7], frame[10], frame[13]), (0x22, 0x11, 0x11));
            // No restart markers, which only types 64 and 65 have.
            assert!(segments.iter().all(|(marker, _)| *marker != 0xdd));
            // JPEG's suggested Huffman tables (ITU-T T.81 Annex K.3), as
            // the counts of their codes of each length say.
            let mut counts: Vec<(u8, [u8; 16])> = Vec::new();
            for &(_, mut body) in segments.iter().filter(|(marker, _)| *marker == 0xc4) {
                while body.len() >= 17 {
                    let mut lengths = [0u8; 16];
                    lengths.copy_from_slice(&body[1..17]);
                    let values: usize = lengths.iter().map(|&count| usize::from(count)).sum();
                    counts.push((body[0], lengths));
                    body = &body[(17 + values).min(body.len())..];
                }
            }
            counts.sort();
            assert_eq!(
                counts,
                [
                    (0x00, [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0]),
                    (0x01, [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0]),
                    (0x10, [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7d]),
                    (0x11, [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 0x77]),
                ]
            );
        }
    }

    /// The Cb, Y0, Cr and Y1 of the two pixels at `x`, `y` in raw lines 320 wide.
    fn raw_pair(lines: &[u8], x: usize, y: usize) -> [u8; 4] {
        let at = y * 640 + x / 2 * 4;
        [lines[at], lines[at + 1], lines[at + 2], lines[at + 3]]
    }

    #[test]
    fn raw_pictures_are_uyvy_lines_in_bt_709_at_video_range() {
        crate::init();
        let mut coder = LowDelay::open(Coding::Raw, (320, 240), 30, 0).expect("no encoder needed");
        // Pure red as BT.709 at video range has it, from a 16:9 camera: 320 by 180, with 30
        // lines of black above and below.
        let mut red = ffmpeg::frame::Video::new(ffmpeg::format::Pixel::YUV420P, 1280, 720);
        for (plane, value) in [(0, 63), (1, 102), (2, 240)] {
            red.data_mut(plane).fill(value);
        }
        red.set_color_space(ffmpeg::color::Space::BT709);
        red.set_color_range(ffmpeg::color::Range::MPEG);
        let units = coder.code(&red);
        assert_eq!(units.len(), 1);
        let (lines, key) = &units[0];
        assert!(*key);
        assert_eq!(lines.len(), 320 * 240 * 2);
        assert_eq!(raw_pair(lines, 160, 10), [128, 16, 128, 16]);
        assert_eq!(raw_pair(lines, 160, 230), [128, 16, 128, 16]);
        let [blue, luma, red, _] = raw_pair(lines, 160, 120);
        assert!(blue.abs_diff(102) <= 3, "Cb {blue}");
        assert!(luma.abs_diff(63) <= 3, "Y {luma}");
        assert!(red.abs_diff(240) <= 3, "Cr {red}");
        // White from a JPEG camera, BT.601 at full range, 4:3 so it fills the picture: video
        // range's white.
        let mut white = ffmpeg::frame::Video::new(ffmpeg::format::Pixel::YUVJ420P, 640, 480);
        for plane in 0..3 {
            white
                .data_mut(plane)
                .fill(if plane == 0 { 255 } else { 128 });
        }
        let units = coder.code(&white);
        let lines = &units[0].0;
        for (x, y) in [(0, 0), (318, 239), (160, 120)] {
            let pair = raw_pair(lines, x, y);
            assert!(
                pair[1].abs_diff(235) <= 2
                    && pair[3].abs_diff(235) <= 2
                    && pair[0].abs_diff(128) <= 2
                    && pair[2].abs_diff(128) <= 2,
                "{pair:?} at {x}, {y}"
            );
        }
    }

    #[test]
    fn a_camera_gives_no_raw_pictures_of_its_own() {
        let camera = Camera {
            input: "lavfi".to_owned(),
            id: "testsrc2".to_owned(),
            name: "test".to_owned(),
        };
        let mode = Mode {
            coding: Coding::Raw,
            width: 320,
            height: 240,
            rate: 30,
        };
        assert!(CodedCamera::open(&camera, mode, |_, _| {}).is_err());
    }
}
