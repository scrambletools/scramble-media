//! A call's pictures coded as H.264 in Annex B, with no B pictures, by
//! the best encoder this computer has, as a browser picks one: the
//! graphics card's own (NVENC, VA-API, AMF, Quick Sync, Media Foundation
//! or VideoToolbox) or the phone's, then Cisco's OpenH264 where the person downloaded
//! it. The bits a second follow what the network bears, and a key
//! picture comes whenever the other side asks.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ffmpeg::format::Pixel;
use ffmpeg_next as ffmpeg;
use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Encoder as OpenH264Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod,
    Profile, RateControlMode, UsageType, VuiConfig,
};
use openh264::formats::YUVSlices;

use super::sizes::{Sizes, fit};
use crate::ffi::{self, HardwareFrames};

/// The largest picture a call sends: 720p, on its side for one taller than wide, its shape kept.
pub const MOST_SIZE: (u32, u32) = (1280, 720);

/// The largest picture a call can send, for one that sends the camera's own.
pub const FULL_SIZE: (u32, u32) = (3840, 2160);

/// The fewest bits a second a picture is coded at.
pub const LEAST_BITS: u64 = 150_000;

/// How long pictures go without a key picture when none is asked for, so
/// one lost heals by itself.
const KEY_EVERY: Duration = Duration::from_secs(10);

/// How far the rate must move, and how long after it last did, before
/// the encoder changes to it, as each change costs a key picture: NVENC
/// and Quick Sync change as they code, the others open again. A fall
/// this far changes it at once.
const CHANGE_BY: f64 = 0.25;
const CHANGE_AFTER: Duration = Duration::from_secs(3);
const CHANGE_FALL: f64 = 0.4;

/// An encoder that has coded none of this many pictures doesn't take their size.
const SILENT: u32 = 30;

/// An encoder a call may code with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Candidate {
    /// One of FFmpeg's encoders, by its name.
    Ffmpeg(&'static str),
    /// FFmpeg's VA-API encoder on a render node, with libva's driver for
    /// it.
    Vaapi {
        node: String,
        driver: Option<String>,
    },
    /// Android's own encoder.
    #[cfg(target_os = "android")]
    MediaCodec,
    /// Cisco's OpenH264, from the library at this path.
    OpenH264(PathBuf),
}

impl std::fmt::Display for Candidate {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ffmpeg(name) => formatter.write_str(name),
            Self::Vaapi {
                node,
                driver: Some(driver),
            } => write!(formatter, "h264_vaapi on {node} ({driver})"),
            Self::Vaapi { node, driver: None } => write!(formatter, "h264_vaapi on {node}"),
            #[cfg(target_os = "android")]
            Self::MediaCodec => formatter.write_str("MediaCodec"),
            Self::OpenH264(_) => formatter.write_str("OpenH264"),
        }
    }
}

/// The encoders to try on this computer, the best first, ending with
/// OpenH264 from `openh264` when given.
pub fn candidates(openh264: Option<&Path>) -> Vec<Candidate> {
    #[cfg(target_os = "android")]
    let mut found = vec![Candidate::MediaCodec];
    #[cfg(not(target_os = "android"))]
    let mut found: Vec<Candidate> = if cfg!(target_vendor = "apple") {
        vec![Candidate::Ffmpeg("h264_videotoolbox")]
    } else if cfg!(windows) {
        ["h264_nvenc", "h264_amf", "h264_qsv", "h264_mf"]
            .into_iter()
            .map(Candidate::Ffmpeg)
            .collect()
    } else {
        let mut found = vec![Candidate::Ffmpeg("h264_nvenc")];
        found.extend(
            vaapi_nodes()
                .into_iter()
                .map(|(node, driver)| Candidate::Vaapi { node, driver }),
        );
        found
    };
    found.extend(openh264.map(|path| Candidate::OpenH264(path.to_owned())));
    found
}

/// The render nodes VA-API may code on, each with libva's driver for its
/// kernel driver, as one set for the whole system (LIBVA_DRIVER_NAME)
/// may name another card's. NVIDIA's are left out: its VA-API driver
/// only decodes, and NVENC codes on them.
#[cfg(not(target_os = "android"))]
fn vaapi_nodes() -> Vec<(String, Option<String>)> {
    let Ok(entries) = std::fs::read_dir("/dev/dri") else {
        return Vec::new();
    };
    let mut nodes: Vec<String> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("renderD"))
        .collect();
    nodes.sort();
    nodes
        .into_iter()
        .filter_map(|name| {
            let kernel = std::fs::read_link(format!("/sys/class/drm/{name}/device/driver"))
                .ok()
                .and_then(|driver| {
                    driver
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                });
            let driver = match kernel.as_deref() {
                Some("nvidia") => return None,
                Some("amdgpu") => Some("radeonsi".to_owned()),
                Some("i915" | "xe") => Some("iHD".to_owned()),
                Some("nouveau") => Some("nouveau".to_owned()),
                _ => None,
            };
            Some((format!("/dev/dri/{name}"), driver))
        })
        .collect()
}

/// A coded picture: one access unit in Annex B, with its parameter sets
/// before it when it is a key picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodedPicture {
    /// When the picture was taken, as given to [`PictureCoder::code`].
    pub time: Duration,
    pub data: Vec<u8>,
    pub key: bool,
}

/// Codes a call's pictures, opening its encoder with the first picture
/// and again when the pictures change size.
pub struct PictureCoder {
    /// Pictures a second the encoder is told to expect.
    rate: u32,
    bits: u64,
    /// How large pictures are, once the app says; until then [`MOST_SIZE`] at most.
    sizes: Option<Sizes>,
    key_wanted: bool,
    /// The candidates to try, in order, and the one that opened last.
    candidates: Vec<Tried>,
    chosen: Option<usize>,
    opened: Option<Opened>,
}

struct Tried {
    candidate: Candidate,
    /// The first of the sizes that it didn't refuse.
    refused: usize,
}

/// An open encoder, and the pictures made ready for it.
struct Opened {
    engine: Engine,
    size: (u32, u32),
    pixel: Pixel,
    scaler: Option<((u32, u32, Pixel), ffmpeg::software::scaling::Context)>,
    scaled: ffmpeg::frame::Video,
    /// The rate it codes at, and since when.
    bits: u64,
    since: Instant,
    last_key: Option<Duration>,
    /// The pictures given to it until it coded one.
    silent: Option<u32>,
}

enum Engine {
    Ffmpeg {
        encoder: ffmpeg::encoder::Video,
        /// Whether it takes a new rate as it codes.
        live_rate: bool,
        /// Where pictures go on the graphics card, for VA-API.
        frames: Option<HardwareFrames>,
        packet: ffmpeg::Packet,
        count: i64,
        /// The time of each picture sent and not yet coded, by its
        /// number.
        times: VecDeque<(i64, Duration)>,
    },
    #[cfg(target_os = "android")]
    MediaCodec(super::mediacodec::Encoder),
    OpenH264(Box<OpenH264Encoder>),
}

impl PictureCoder {
    /// A coder for about `rate` pictures a second at `bits` a second,
    /// trying this computer's encoders, then OpenH264 from `openh264`.
    pub fn new(rate: u32, bits: u64, openh264: Option<&Path>) -> Self {
        let mut candidates = candidates(openh264);
        if cfg!(test) {
            candidates.push(Candidate::Ffmpeg("libx264"));
        }
        Self::with(candidates, rate, bits)
    }

    /// A coder trying only `candidates`, in order.
    pub fn with(candidates: Vec<Candidate>, rate: u32, bits: u64) -> Self {
        crate::init();
        Self {
            rate: rate.clamp(1, 60),
            bits: bits.max(LEAST_BITS),
            sizes: None,
            key_wanted: false,
            candidates: candidates
                .into_iter()
                .map(|candidate| Tried {
                    candidate,
                    refused: 0,
                })
                .collect(),
            chosen: None,
            opened: None,
        }
    }

    /// The encoder coding now, once a picture has been coded.
    pub fn encoder(&self) -> Option<&Candidate> {
        self.opened.as_ref()?;
        self.chosen.map(|chosen| &self.candidates[chosen].candidate)
    }

    /// The size pictures are coded at now, once one has been.
    pub fn size(&self) -> Option<(u32, u32)> {
        self.opened.as_ref().map(|opened| opened.size)
    }

    /// Codes pictures at most `most` big from now on, up to [`FULL_SIZE`],
    /// and smaller while the bits a second are too few for that, an encoder
    /// refuses it or this computer doesn't keep up.
    pub fn set_most(&mut self, most: (u32, u32)) {
        self.sizes = Some(Sizes::new(most, self.rate));
        for tried in &mut self.candidates {
            tried.refused = 0;
        }
    }

    /// Notes that pictures of `shape` come faster than they are coded.
    pub(super) fn fell_behind(&mut self, shape: (u32, u32)) {
        let refused = self
            .chosen
            .map_or(0, |chosen| self.candidates[chosen].refused);
        if let Some(sizes) = &mut self.sizes {
            sizes.fell_behind(refused, shape, Instant::now());
        }
    }

    fn size_for(&self, candidate: usize, shape: (u32, u32)) -> (u32, u32) {
        let most = self.sizes.as_ref().map_or(MOST_SIZE, |sizes| {
            sizes.most(
                self.candidates
                    .get(candidate)
                    .map_or(0, |tried| tried.refused),
            )
        });
        fitted_size(shape, most)
    }

    /// Has `candidate` code smaller pictures, if it may.
    fn make_smaller(&mut self, candidate: usize, shape: (u32, u32)) -> bool {
        let tried = &mut self.candidates[candidate];
        let smaller = self
            .sizes
            .as_ref()
            .and_then(|sizes| sizes.smaller(tried.refused, shape));
        if let Some(step) = smaller {
            tried.refused = step;
        }
        smaller.is_some()
    }

    /// Whether any encoder is left to try: none is once each has failed.
    pub fn has_candidates(&self) -> bool {
        !self.candidates.is_empty()
    }

    /// Codes at `bits` a second from now on, as soon as the encoder can.
    pub fn set_bits(&mut self, bits: u64) {
        self.bits = bits.max(LEAST_BITS);
    }

    /// Makes the next picture a key picture.
    pub fn want_key(&mut self) {
        self.key_wanted = true;
    }

    /// Codes `frame`, taken at `time`, giving what the encoder has done.
    pub fn code(
        &mut self,
        frame: &ffmpeg::frame::Video,
        time: Duration,
    ) -> Result<Vec<CodedPicture>, String> {
        let shape = (frame.width(), frame.height());
        if let Some(sizes) = &mut self.sizes {
            sizes.follow(self.bits, Instant::now());
        }
        let size = self.size_for(self.chosen.unwrap_or(0), shape);
        let (reopen, change) = match &self.opened {
            None => (true, false),
            Some(opened) => {
                let change = self.rate_changes(opened);
                (
                    opened.size != size || (change && !opened.live_rate()),
                    change,
                )
            }
        };
        // What the old encoder still holds goes out before the new one starts.
        let mut coded = Vec::new();
        if reopen {
            coded = self.finish();
            self.opened = None;
            self.open(shape)?;
        }
        let Some(opened) = self.opened.as_mut() else {
            return Err("no encoder".into());
        };
        if change && !reopen {
            opened.bits = self.bits;
            opened.since = Instant::now();
            match &mut opened.engine {
                Engine::Ffmpeg { encoder, .. } => {
                    ffi::set_bit_rate(encoder, i64::try_from(self.bits).unwrap_or(i64::MAX));
                }
                #[cfg(target_os = "android")]
                Engine::MediaCodec(encoder) => encoder.set_bits(self.bits),
                Engine::OpenH264(_) => {}
            }
        }
        let key = std::mem::take(&mut self.key_wanted)
            || opened
                .last_key
                .is_none_or(|last| time.saturating_sub(last) >= KEY_EVERY);
        let result = opened.code(frame, time, key).and_then(|more| {
            opened.silent = match opened.silent {
                Some(given) if more.is_empty() => Some(given + 1),
                _ => None,
            };
            if self.sizes.is_some() && opened.silent == Some(SILENT) {
                return Err("it codes nothing".into());
            }
            Ok(more)
        });
        match result {
            Ok(more) => {
                coded.extend(more);
                Ok(coded)
            }
            Err(error) => {
                // One that never coded a picture may take smaller ones; one that fails as it runs is passed over for the next.
                let started = opened.silent.is_none();
                if let Some(chosen) = self.chosen {
                    eprintln!(
                        "scramble-media: {} failed at {}x{}: {error}",
                        self.candidates[chosen].candidate, size.0, size.1
                    );
                    if started || !self.make_smaller(chosen, shape) {
                        self.candidates.remove(chosen);
                        self.chosen = None;
                    }
                }
                self.opened = None;
                self.key_wanted = true;
                Err(error)
            }
        }
    }

    /// The pictures the encoder still holds, as a call ends.
    pub fn finish(&mut self) -> Vec<CodedPicture> {
        let Some(opened) = self.opened.as_mut() else {
            return Vec::new();
        };
        let mut coded = Vec::new();
        if let Engine::Ffmpeg { encoder, .. } = &mut opened.engine {
            let _ = encoder.send_eof();
            opened.engine.receive(&mut coded);
        }
        #[cfg(target_os = "android")]
        if let Engine::MediaCodec(encoder) = &mut opened.engine {
            encoder.finish(&mut coded);
        }
        coded
    }

    /// Whether the encoder should change to the rate wanted now.
    fn rate_changes(&self, opened: &Opened) -> bool {
        if opened.bits == self.bits {
            return false;
        }
        let change = (self.bits as f64 - opened.bits as f64) / opened.bits as f64;
        change <= -CHANGE_FALL
            || (change.abs() >= CHANGE_BY && opened.since.elapsed() >= CHANGE_AFTER)
    }

    /// Opens the first candidate that opens for pictures of `shape`, or for
    /// smaller ones where it may, starting from the one that opened before.
    fn open(&mut self, shape: (u32, u32)) -> Result<(), String> {
        let start = self.chosen.unwrap_or(0);
        let order = (start..self.candidates.len()).chain(0..start);
        for index in order {
            loop {
                let size = self.size_for(index, shape);
                if let Some((engine, pixel)) = self.open_at(index, size) {
                    if self.chosen != Some(index) {
                        eprintln!(
                            "scramble-media: a call's pictures code with {} at {}x{}",
                            self.candidates[index].candidate, size.0, size.1
                        );
                    }
                    self.chosen = Some(index);
                    self.opened = Some(Opened {
                        engine,
                        size,
                        pixel,
                        scaler: None,
                        scaled: ffmpeg::frame::Video::new(pixel, size.0, size.1),
                        bits: self.bits,
                        since: Instant::now(),
                        last_key: None,
                        silent: Some(0),
                    });
                    return Ok(());
                }
                if !self.make_smaller(index, shape) {
                    break;
                }
            }
        }
        // None will, so none is tried again.
        let size = self.size_for(start, shape);
        self.candidates.clear();
        self.chosen = None;
        Err(format!(
            "no H.264 encoder opens here for {}x{} pictures",
            size.0, size.1
        ))
    }

    fn open_at(&self, index: usize, size: (u32, u32)) -> Option<(Engine, Pixel)> {
        match &self.candidates[index].candidate {
            Candidate::OpenH264(path) => open_openh264(path, self.rate, self.bits),
            #[cfg(target_os = "android")]
            Candidate::MediaCodec => {
                super::mediacodec::Encoder::open(size, self.rate, self.bits, KEY_EVERY)
                    .map(|encoder| (encoder.pixel(), encoder))
                    .map(|(pixel, encoder)| (Engine::MediaCodec(encoder), pixel))
            }
            candidate => open_ffmpeg(candidate, size, self.rate, self.bits),
        }
    }
}

/// The size pictures `shape` big are coded at: no larger than `most`
/// either way, turned on its side for pictures taller than wide, nor than
/// they are, their shape kept, with even sides.
fn fitted_size(shape: (u32, u32), most: (u32, u32)) -> (u32, u32) {
    let (width, height) = fit(shape, most);
    // Android's encoders all take sides that are whole macroblocks, and few others.
    let step = if cfg!(target_os = "android") { 16 } else { 2 };
    let even = |value: u32| (value & !(step - 1)).max(step);
    (even(width), even(height))
}

/// Opens FFmpeg's `candidate` for pictures `size` big, and the pixel
/// format it takes them in, or nothing if it won't.
fn open_ffmpeg(
    candidate: &Candidate,
    size: (u32, u32),
    rate: u32,
    bits: u64,
) -> Option<(Engine, Pixel)> {
    let name = match candidate {
        Candidate::Ffmpeg(name) => name,
        Candidate::Vaapi { .. } => "h264_vaapi",
        #[cfg(target_os = "android")]
        Candidate::MediaCodec => return None,
        Candidate::OpenH264(_) => return None,
    };
    let codec = ffmpeg::encoder::find_by_name(name)?;
    let formats: Vec<Pixel> = codec
        .video()
        .ok()?
        .formats()
        .map(Iterator::collect)
        .unwrap_or_default();
    let through_memory = formats.contains(&Pixel::VAAPI);
    let pixel = if through_memory || formats.contains(&Pixel::NV12) {
        Pixel::NV12
    } else if formats.contains(&Pixel::YUV420P) {
        Pixel::YUV420P
    } else {
        return None;
    };
    let mut encoder = ffmpeg::codec::Context::new_with_codec(codec)
        .encoder()
        .video()
        .ok()?;
    let frame_rate = i32::try_from(rate).unwrap_or(30);
    encoder.set_width(size.0);
    encoder.set_height(size.1);
    encoder.set_format(pixel);
    encoder.set_time_base(ffmpeg::Rational::new(1, frame_rate));
    encoder.set_frame_rate(Some(ffmpeg::Rational::new(frame_rate, 1)));
    encoder.set_aspect_ratio(ffmpeg::Rational::new(1, 1));
    encoder.set_max_b_frames(0);
    encoder.set_gop(rate.saturating_mul(KEY_EVERY.as_secs() as u32));
    ffi::set_bit_rate(&mut encoder, i64::try_from(bits).unwrap_or(i64::MAX));
    encoder.set_colorspace(ffmpeg::color::Space::BT709);
    encoder.set_color_range(ffmpeg::color::Range::MPEG);
    encoder.set_color_primaries(ffmpeg::color::Primaries::BT709);
    encoder.set_color_transfer_characteristic(ffmpeg::color::TransferCharacteristic::BT709);
    let frames = if through_memory {
        let (node, driver) = match candidate {
            Candidate::Vaapi { node, driver } => (Some(node.as_str()), driver.as_deref()),
            _ => (None, None),
        };
        Some(HardwareFrames::vaapi_on(
            &mut encoder,
            node,
            driver,
            size.0,
            size.1,
            pixel,
        )?)
    } else {
        None
    };
    let mut options = ffmpeg::Dictionary::new();
    let live_rate = match name {
        "h264_nvenc" => {
            options.set("preset", "p2");
            options.set("tune", "ll");
            options.set("rc", "cbr");
            options.set("zerolatency", "1");
            options.set("delay", "0");
            options.set("forced-idr", "1");
            options.set("profile", "baseline");
            true
        }
        "h264_vaapi" => {
            options.set("rc_mode", "CBR");
            options.set("profile", "constrained_baseline");
            options.set("async_depth", "1");
            false
        }
        "h264_qsv" => {
            options.set("preset", "veryfast");
            options.set("profile", "baseline");
            options.set("forced_idr", "1");
            options.set("look_ahead", "0");
            options.set("async_depth", "1");
            options.set("low_delay_brc", "1");
            true
        }
        "h264_amf" => {
            options.set("usage", "ultralowlatency");
            options.set("rc", "cbr");
            options.set("profile", "constrained_baseline");
            options.set("header_insertion_mode", "idr");
            options.set("forced_idr", "1");
            false
        }
        "h264_mf" => {
            options.set("rate_control", "cbr");
            options.set("scenario", "video_conference");
            options.set("hw_encoding", "1");
            false
        }
        "h264_videotoolbox" => {
            options.set("realtime", "1");
            options.set("profile", "constrained_baseline");
            options.set("prio_speed", "1");
            false
        }
        #[cfg(test)]
        "libx264" => {
            options.set("preset", "ultrafast");
            options.set("tune", "zerolatency");
            false
        }
        _ => false,
    };
    // NVENC starts CUDA as it opens.
    let encoder = {
        let _starting = crate::ffi::driver_starting();
        encoder.open_as_with(codec, options).ok()?
    };
    Some((
        Engine::Ffmpeg {
            encoder,
            live_rate,
            frames,
            packet: ffmpeg::Packet::empty(),
            count: 0,
            times: VecDeque::new(),
        },
        pixel,
    ))
}

/// Opens Cisco's OpenH264 from the library at `path`, if it is one of
/// Cisco's builds, for pictures in planar 4:2:0.
fn open_openh264(path: &Path, rate: u32, bits: u64) -> Option<(Engine, Pixel)> {
    let api = match OpenH264API::from_blob_path(path) {
        Ok(api) => api,
        Err(error) => {
            eprintln!("scramble-media: OpenH264 at {}: {error}", path.display());
            return None;
        }
    };
    let config = EncoderConfig::new()
        .bitrate(BitRate::from_bps(u32::try_from(bits).unwrap_or(u32::MAX)))
        .max_frame_rate(FrameRate::from_hz(rate as f32))
        .rate_control_mode(RateControlMode::Bitrate)
        .usage_type(UsageType::CameraVideoRealTime)
        .profile(Profile::Baseline)
        .skip_frames(false)
        .intra_frame_period(IntraFramePeriod::from_num_frames(
            rate.saturating_mul(KEY_EVERY.as_secs() as u32),
        ))
        .vui(VuiConfig::bt709());
    let encoder = OpenH264Encoder::with_api_config(api, config).ok()?;
    Some((Engine::OpenH264(Box::new(encoder)), Pixel::YUV420P))
}

impl Opened {
    fn live_rate(&self) -> bool {
        match self.engine {
            Engine::Ffmpeg { live_rate, .. } => live_rate,
            #[cfg(target_os = "android")]
            Engine::MediaCodec(_) => true,
            Engine::OpenH264(_) => false,
        }
    }

    fn code(
        &mut self,
        frame: &ffmpeg::frame::Video,
        time: Duration,
        key: bool,
    ) -> Result<Vec<CodedPicture>, String> {
        let shape = (frame.width(), frame.height(), frame.format());
        if self.scaler.as_ref().is_none_or(|(had, _)| *had != shape) {
            let scaler = ffmpeg::software::scaling::Context::get(
                shape.2,
                shape.0,
                shape.1,
                self.pixel,
                self.size.0,
                self.size.1,
                ffmpeg::software::scaling::Flags::BILINEAR,
            )
            .map_err(|error| error.to_string())?;
            self.scaler = Some((shape, scaler));
        }
        let Some((_, scaler)) = self.scaler.as_mut() else {
            return Err("no scaler".into());
        };
        scaler
            .run(frame, &mut self.scaled)
            .map_err(|error| error.to_string())?;
        if key {
            self.last_key = Some(time);
        }
        let mut coded = Vec::new();
        match &mut self.engine {
            Engine::Ffmpeg {
                encoder,
                frames,
                count,
                times,
                ..
            } => {
                let number = *count;
                *count += 1;
                self.scaled.set_pts(Some(number));
                self.scaled.set_kind(if key {
                    ffmpeg::picture::Type::I
                } else {
                    ffmpeg::picture::Type::None
                });
                times.push_back((number, time));
                let sent = match frames {
                    Some(frames) => {
                        let uploaded = frames
                            .upload(&self.scaled)
                            .ok_or("could not copy the picture to the graphics card")?;
                        encoder.send_frame(&uploaded)
                    }
                    None => encoder.send_frame(&self.scaled),
                };
                sent.map_err(|error| error.to_string())?;
                self.engine.receive(&mut coded);
            }
            #[cfg(target_os = "android")]
            Engine::MediaCodec(encoder) => {
                let taken = encoder.code(&self.scaled, time, key, &mut coded)?;
                if key && !taken {
                    self.last_key = None;
                }
            }
            Engine::OpenH264(encoder) => {
                if key {
                    encoder.force_intra_frame();
                }
                let (width, height) = (self.size.0 as usize, self.size.1 as usize);
                let strides = (
                    self.scaled.stride(0),
                    self.scaled.stride(1),
                    self.scaled.stride(2),
                );
                let yuv = YUVSlices::new(
                    (
                        &self.scaled.data(0)[..strides.0 * height],
                        &self.scaled.data(1)[..strides.1 * (height / 2)],
                        &self.scaled.data(2)[..strides.2 * (height / 2)],
                    ),
                    (width, height),
                    strides,
                );
                let stream = encoder.encode(&yuv).map_err(|error| error.to_string())?;
                let kind = stream.frame_type();
                let data = stream.to_vec();
                if !data.is_empty() && kind != FrameType::Skip {
                    coded.push(CodedPicture {
                        time,
                        data,
                        key: kind == FrameType::IDR,
                    });
                }
            }
        }
        Ok(coded)
    }
}

impl Engine {
    /// Takes what FFmpeg's encoder has coded, each with its picture's
    /// time.
    fn receive(&mut self, coded: &mut Vec<CodedPicture>) {
        let Engine::Ffmpeg {
            encoder,
            packet,
            times,
            ..
        } = self
        else {
            return;
        };
        while encoder.receive_packet(packet).is_ok() {
            let Some(data) = packet.data() else {
                continue;
            };
            let number = packet.pts().unwrap_or(-1);
            while times.front().is_some_and(|(sent, _)| *sent < number) {
                times.pop_front();
            }
            let time = match times.front() {
                Some((sent, time)) if *sent == number => {
                    let time = *time;
                    times.pop_front();
                    time
                }
                _ => continue,
            };
            coded.push(CodedPicture {
                time,
                data: data.to_vec(),
                key: packet.is_key(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_fit_without_growing() {
        assert_eq!(fitted_size((1920, 1080), MOST_SIZE), (1280, 720));
        assert_eq!(fitted_size((1280, 720), MOST_SIZE), (1280, 720));
        assert_eq!(fitted_size((640, 480), MOST_SIZE), (640, 480));
        assert_eq!(fitted_size((1440, 1080), MOST_SIZE), (960, 720));
        assert_eq!(fitted_size((1080, 1920), MOST_SIZE), (720, 1280));
        if cfg!(not(target_os = "android")) {
            assert_eq!(fitted_size((641, 361), MOST_SIZE), (640, 360));
        }
    }

    /// A picture as a camera might take it, `number` in a run: a smooth
    /// background with a patterned square moving 4 pixels a picture.
    fn picture(number: u32, size: (u32, u32)) -> ffmpeg::frame::Video {
        let mut frame = ffmpeg::frame::Video::new(Pixel::YUV420P, size.0, size.1);
        let stride = frame.stride(0);
        let left = (number as usize * 4) % (size.0 as usize - 200);
        let data = frame.data_mut(0);
        for row in 0..size.1 as usize {
            for column in 0..size.0 as usize {
                let inside = (left..left + 200).contains(&column) && (200..400).contains(&row);
                data[row * stride + column] = if inside {
                    let (x, y) = (column - left, row - 200);
                    (((x / 20 + y / 20) % 2) * 150 + 50) as u8
                } else {
                    (column * 100 / size.0 as usize + row * 80 / size.1 as usize + 40) as u8
                };
            }
        }
        for plane in 1..3 {
            frame.data_mut(plane).fill(128);
        }
        frame
    }

    /// The NAL unit types in an Annex B access unit.
    fn units(data: &[u8]) -> Vec<u8> {
        let mut found = Vec::new();
        let mut at = 0;
        while at + 3 < data.len() {
            if data[at..at + 3] == [0, 0, 1] {
                found.push(data[at + 3] & 0x1f);
                at += 3;
            } else {
                at += 1;
            }
        }
        found
    }

    /// Each encoder that opens here codes 90 pictures that FFmpeg decodes,
    /// with key pictures, parameter sets first, when asked for and at the
    /// start, and goes on through a fall in the rate.
    #[test]
    fn each_encoder_here_codes_what_a_decoder_takes() {
        crate::init();
        let size = (1280, 720);
        // Cisco's OpenH264 too, where OPENH264_LIBRARY names it.
        let openh264 = std::env::var_os("OPENH264_LIBRARY").map(PathBuf::from);
        for candidate in candidates(openh264.as_deref()) {
            let mut coder = PictureCoder::with(vec![candidate.clone()], 30, 1_500_000);
            let mut coded = Vec::new();
            let first = coder.code(&picture(0, size), Duration::ZERO);
            let Ok(first) = first else {
                eprintln!("{candidate}: does not open here");
                continue;
            };
            coded.extend(first);
            for number in 1..90u32 {
                if number == 45 {
                    coder.want_key();
                }
                if number == 60 {
                    coder.set_bits(600_000);
                }
                let time = Duration::from_millis(u64::from(number) * 1000 / 30);
                coded.extend(coder.code(&picture(number, size), time).unwrap());
            }
            coded.extend(coder.finish());
            let keys: Vec<usize> = (0..coded.len()).filter(|at| coded[*at].key).collect();
            assert_eq!(coded.len(), 90, "{candidate}: key at {keys:?}");
            let bytes = |range: std::ops::Range<usize>| {
                coded[range]
                    .iter()
                    .map(|coded| coded.data.len())
                    .sum::<usize>()
            };
            eprintln!(
                "{candidate}: {} pictures, key at {keys:?}, {} bytes in 1 to 59, {} in 61 to 89",
                coded.len(),
                bytes(1..45) + bytes(46..60),
                bytes(61..90)
            );
            let (before, after) = (
                (bytes(1..45) + bytes(46..60)) as f64 / 58.0,
                bytes(61..90) as f64 / 29.0,
            );
            // A coder that spends less than the lower rate on this picture has nothing to cut, as OpenH264 does.
            let lower = 600_000.0 / 8.0 / 30.0;
            if before > lower {
                assert!(
                    after < before * 0.7,
                    "{candidate}: {before:.0} bytes a picture before the fall, {after:.0} after"
                );
            } else {
                assert!(
                    after < lower,
                    "{candidate}: {after:.0} bytes a picture after the fall, more than {lower:.0}"
                );
            }
            let times: Vec<Duration> = coded.iter().map(|coded| coded.time).collect();
            assert!(
                times.windows(2).all(|pair| pair[0] < pair[1]),
                "{candidate}"
            );
            for (index, picture) in coded.iter().enumerate() {
                let units = units(&picture.data);
                if index == 0 || index == 45 {
                    assert!(picture.key, "{candidate}: picture {index} is not a key one");
                }
                if picture.key {
                    assert!(
                        units.contains(&7) && units.contains(&8) && units.contains(&5),
                        "{candidate}: key picture {index} has units {units:?}"
                    );
                }
            }
            let codec = ffmpeg::decoder::find(ffmpeg::codec::Id::H264).unwrap();
            let mut decoder = ffmpeg::codec::Context::new_with_codec(codec)
                .decoder()
                .video()
                .unwrap();
            let mut decoded = 0;
            let mut frame = ffmpeg::frame::Video::empty();
            for picture in &coded {
                decoder
                    .send_packet(&ffmpeg::Packet::copy(&picture.data))
                    .unwrap();
                while decoder.receive_frame(&mut frame).is_ok() {
                    assert_eq!((frame.width(), frame.height()), size);
                    decoded += 1;
                }
            }
            decoder.send_eof().unwrap();
            while decoder.receive_frame(&mut frame).is_ok() {
                decoded += 1;
            }
            assert_eq!(decoded, 90, "{candidate}");
        }
    }

    /// The encoders to test here: this computer's, and x264.
    fn testable() -> Vec<Candidate> {
        let openh264 = std::env::var_os("OPENH264_LIBRARY").map(PathBuf::from);
        let mut found = candidates(openh264.as_deref());
        found.push(Candidate::Ffmpeg("libx264"));
        found
    }

    /// The sizes a decoder gives of `coded`, each once in a row, and how many pictures.
    fn decoded(coded: &[CodedPicture]) -> (Vec<(u32, u32)>, usize) {
        let codec = ffmpeg::decoder::find(ffmpeg::codec::Id::H264).unwrap();
        let mut decoder = ffmpeg::codec::Context::new_with_codec(codec)
            .decoder()
            .video()
            .unwrap();
        let mut sizes = Vec::new();
        let mut frame = ffmpeg::frame::Video::empty();
        let mut take = |decoder: &mut ffmpeg::decoder::Video| {
            while decoder.receive_frame(&mut frame).is_ok() {
                sizes.push((frame.width(), frame.height()));
            }
        };
        for picture in coded {
            decoder
                .send_packet(&ffmpeg::Packet::copy(&picture.data))
                .unwrap();
            take(&mut decoder);
        }
        decoder.send_eof().unwrap();
        take(&mut decoder);
        let count = sizes.len();
        sizes.dedup();
        (sizes, count)
    }

    /// Each encoder here codes the camera's own size, or the largest it
    /// takes, and a smaller one once the bits fall, from a key picture.
    #[test]
    fn a_camera_goes_out_in_full_and_smaller_as_the_bits_fall() {
        let camera = picture(0, FULL_SIZE);
        for candidate in testable() {
            let mut coder = PictureCoder::with(vec![candidate.clone()], 30, 15_000_000);
            coder.set_most(FULL_SIZE);
            let (mut coded, mut sizes) = (Vec::new(), Vec::new());
            for number in 0..50u32 {
                if number == 40 {
                    coder.set_bits(400_000);
                }
                let time = Duration::from_millis(u64::from(number) * 1000 / 30);
                match coder.code(&camera, time) {
                    Ok(more) => {
                        coded.extend(more);
                        sizes.extend(coder.size());
                    }
                    Err(error) => eprintln!("{candidate}: {error}"),
                }
                if !coder.has_candidates() {
                    break;
                }
            }
            if !coder.has_candidates() {
                eprintln!("{candidate}: does not open here");
                continue;
            }
            coded.extend(coder.finish());
            sizes.dedup();
            let (given, count) = decoded(&coded);
            eprintln!("{candidate}: {count} pictures, {given:?}");
            assert_eq!(given, sizes, "{candidate}");
            assert_eq!(given.last(), Some(&fitted_size(FULL_SIZE, (640, 360))));
            assert!(given[0].0 >= 1280, "{candidate}");
            assert_eq!(count, coded.len(), "{candidate}");
            for picture in &coded {
                if crate::ffi::h264_size(&picture.data).is_some() {
                    assert!(picture.key, "{candidate}");
                }
            }
        }
    }

    #[test]
    fn an_encoder_that_refuses_a_size_gets_a_smaller_one_first() {
        let camera = (3840, 2160);
        let none = Candidate::Ffmpeg("none");
        let mut coder = PictureCoder::with(vec![none.clone(), none.clone()], 30, 15_000_000);
        coder.set_most(FULL_SIZE);
        assert_eq!(coder.size_for(1, camera), FULL_SIZE);
        assert!(coder.make_smaller(1, camera));
        assert_eq!(coder.size_for(1, camera), (2560, 1440));
        assert_eq!(coder.size_for(0, camera), FULL_SIZE);
        while coder.make_smaller(1, camera) {}
        assert!(coder.size_for(1, camera).0 <= 480);
        // Asked for anew, it is tried in full again.
        coder.set_most(FULL_SIZE);
        assert_eq!(coder.size_for(1, camera), FULL_SIZE);
        // Until the app says, nothing gets smaller.
        let mut usual = PictureCoder::with(vec![none], 30, 150_000);
        assert!(!usual.make_smaller(0, camera));
        assert_eq!(usual.size_for(0, camera), MOST_SIZE);
    }
}
