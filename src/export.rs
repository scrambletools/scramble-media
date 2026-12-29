//! Exporting a file, as edited, to a new one: its picture to H.264, HEVC
//! or AV1, on a graphics card's encoder where one opens, else on the
//! processor, with its sound as AAC; its picture alone as a GIF; or the
//! sound alone, compressed or lossless. Pictures are turned and flipped
//! as the edit says, and made smaller when asked.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ffmpeg::format::Pixel;
use ffmpeg_next as ffmpeg;

use crate::edit::{Edit, Span, Transform};
use crate::ffi;
use crate::info::{self, MediaInfo};

/// What an export makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Format {
    H264,
    Hevc,
    Av1,
    /// The picture alone, at most [`GIF_RATE`] pictures a second, each
    /// with a palette of its own, looping for ever.
    Gif,
    /// The sound alone.
    Sound(Sound),
}

/// The most pictures a second a GIF is made with.
pub const GIF_RATE: u32 = 15;

/// The gif muxer's time base, which no two pictures may share a tick of.
const GIF_TICK: ffmpeg::Rational = ffmpeg::Rational(1, 100);

impl Format {
    /// The formats of pictures.
    pub const VIDEO: [Format; 3] = [Format::H264, Format::Hevc, Format::Av1];

    /// The format's name in the settings file.
    pub fn key(self) -> &'static str {
        match self {
            Format::H264 => "h264",
            Format::Hevc => "hevc",
            Format::Av1 => "av1",
            Format::Gif => "gif",
            Format::Sound(sound) => sound.key(),
        }
    }

    pub fn from_key(key: &str) -> Option<Format> {
        Format::VIDEO
            .into_iter()
            .chain([Format::Gif])
            .find(|format| format.key().eq_ignore_ascii_case(key.trim()))
            .or_else(|| Sound::from_key(key).map(Format::Sound))
    }

    /// The file name ending its files usually have.
    pub fn extension(self) -> &'static str {
        match self {
            Format::Sound(sound) => sound.extension(),
            Format::Gif => "gif",
            _ => "mp4",
        }
    }

    /// Whether its files hold sound.
    pub fn has_sound(self) -> bool {
        self != Format::Gif
    }

    /// Whether this system's FFmpeg has an encoder for it at all, and for
    /// a GIF, its muxer and palette filters.
    pub fn available(self) -> bool {
        crate::init();
        match self {
            Format::Sound(sound) => sound.available(),
            _ => candidates(self)
                .iter()
                .any(|candidate| ffmpeg::encoder::find_by_name(candidate.name).is_some()),
        }
    }
}

/// What sound alone is exported as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Sound {
    Aac,
    Mp3,
    Opus,
    Flac,
    /// Apple Lossless.
    Alac,
    /// Uncompressed, in a WAV file.
    Wav,
}

impl Sound {
    pub const ALL: [Sound; 6] = [
        Sound::Aac,
        Sound::Mp3,
        Sound::Opus,
        Sound::Flac,
        Sound::Alac,
        Sound::Wav,
    ];

    /// Its name in settings, as `flac`.
    pub fn key(self) -> &'static str {
        match self {
            Sound::Aac => "aac",
            Sound::Mp3 => "mp3",
            Sound::Opus => "opus",
            Sound::Flac => "flac",
            Sound::Alac => "alac",
            Sound::Wav => "wav",
        }
    }

    /// The format of that name in settings.
    pub fn from_key(key: &str) -> Option<Sound> {
        Sound::ALL
            .into_iter()
            .find(|sound| sound.key().eq_ignore_ascii_case(key.trim()))
    }

    /// Whether it keeps the sound exactly.
    pub fn lossless(self) -> bool {
        matches!(self, Sound::Flac | Sound::Alac | Sound::Wav)
    }

    /// The qualities offered: bit rates in kb/s for two channels, or for
    /// lossless sound, bits per sample.
    pub fn qualities(self) -> &'static [u32] {
        match self {
            Sound::Aac | Sound::Mp3 => &[128, 192, 256, 320],
            Sound::Opus => &[64, 96, 128, 192],
            Sound::Flac | Sound::Alac | Sound::Wav => &[16, 24],
        }
    }

    /// The quality offered first: plenty for listening, or CD quality.
    pub fn usual_quality(self) -> u32 {
        match self {
            Sound::Aac | Sound::Mp3 => 256,
            Sound::Opus => 128,
            Sound::Flac | Sound::Alac | Sound::Wav => 16,
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Sound::Aac | Sound::Alac => "m4a",
            Sound::Mp3 => "mp3",
            Sound::Opus => "opus",
            Sound::Flac => "flac",
            Sound::Wav => "wav",
        }
    }

    /// FFmpeg's muxer for its files.
    pub(crate) fn muxer(self) -> &'static str {
        match self {
            Sound::Aac | Sound::Alac => "ipod",
            Sound::Mp3 => "mp3",
            Sound::Opus => "opus",
            Sound::Flac => "flac",
            Sound::Wav => "wav",
        }
    }

    /// FFmpeg's encoders for it at `quality`, best first: Apple's AAC
    /// encoder where there is one, as it sounds better.
    fn encoders(self, quality: u32) -> &'static [&'static str] {
        match self {
            Sound::Aac if cfg!(target_vendor = "apple") => &["aac_at", "aac"],
            Sound::Aac => &["aac"],
            Sound::Mp3 => &["libmp3lame"],
            Sound::Opus => &["libopus"],
            Sound::Flac => &["flac"],
            Sound::Alac => &["alac"],
            Sound::Wav if quality > 16 => &["pcm_s24le"],
            Sound::Wav => &["pcm_s16le"],
        }
    }

    /// Whether this system's FFmpeg can encode it.
    pub fn available(self) -> bool {
        self.encoders(self.usual_quality())
            .iter()
            .any(|name| ffmpeg::encoder::find_by_name(name).is_some())
    }

    /// The sample rate sound `rate` Hz is exported at, at `quality`: its
    /// own where the format takes it, else 48 kHz, else the highest the
    /// format takes.
    pub fn rate_for(self, quality: u32, rate: u32) -> u32 {
        let takes: Vec<i32> = self
            .encoders(quality)
            .iter()
            .find_map(|name| ffmpeg::encoder::find_by_name(name))
            .and_then(|codec| codec.audio().ok())
            .and_then(|audio| audio.rates().map(Iterator::collect))
            .unwrap_or_default();
        sample_rate(rate.max(1), &takes)
    }
}

/// An encoder an export can use: FFmpeg's name for it, and whether it
/// runs on a graphics card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Encoder {
    pub name: &'static str,
    pub hardware: bool,
}

/// What to export and how.
#[derive(Debug, Clone)]
pub struct Job {
    pub source: PathBuf,
    /// The edit to export, or the whole file as it is.
    pub edit: Option<Arc<Edit>>,
    /// The picture and sound streams to export, as they play.
    pub video: Option<usize>,
    pub audio: Option<usize>,
    pub format: Format,
    /// The picture's shorter side, in pixels, when smaller than the
    /// file's.
    pub lines: Option<u32>,
    /// The sound's quality when it is exported alone, as its format
    /// counts it.
    pub quality: Option<u32>,
    /// Decode and encode on a graphics card where one does it.
    pub hardware: bool,
    pub destination: PathBuf,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ExportEvent {
    /// The export started, its picture encoded by this encoder.
    Started(Option<Encoder>),
    /// This share of it is done, 0 to 1.
    Progress(f64),
    Finished(Result<PathBuf, ExportError>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum ExportError {
    Cancelled,
    Failed(String),
}

impl std::fmt::Display for ExportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExportError::Cancelled => formatter.write_str("cancelled"),
            ExportError::Failed(reason) => formatter.write_str(reason),
        }
    }
}

/// An export under way on a thread of its own. Dropping it cancels it.
pub struct Export {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Export {
    /// Starts `job`; `events` hears how it goes, from its thread.
    pub fn start(job: Job, events: impl Fn(ExportEvent) + Send + 'static) -> Self {
        crate::init();
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("plaa-export".into())
                .spawn(move || {
                    let temporary = temporary_path(&job.destination);
                    let result = run(&job, &temporary, &stop, &events);
                    if result.is_err() {
                        let _ = std::fs::remove_file(&temporary);
                    }
                    let result = result.and_then(|()| {
                        put_in_place(&temporary, &job.destination)
                            .map(|()| job.destination.clone())
                            .map_err(|error| ExportError::Failed(error.to_string()))
                    });
                    events(ExportEvent::Finished(result));
                })
                .ok()
        };
        Self { stop, thread }
    }

    pub fn cancel(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Drop for Export {
    fn drop(&mut self) {
        self.cancel();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Where an export is written until it is done: a hidden file beside the
/// one asked for, so a file of that name stays until it is replaced
/// whole. Where only the file itself may be made there, as in the Mac App
/// Store's sandbox after a save dialog, it is one among the system's
/// temporary files.
pub(crate) fn temporary_path(destination: &Path) -> PathBuf {
    let beside = destination.with_file_name(temporary_name(destination, ""));
    let made = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&beside);
    match made {
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            static NUMBER: AtomicUsize = AtomicUsize::new(0);
            let number = NUMBER.fetch_add(1, Ordering::Relaxed);
            let tag = format!(".{}-{number}", std::process::id());
            std::env::temp_dir().join(temporary_name(destination, &tag))
        }
        _ => beside,
    }
}

/// The hidden name `destination` has until it is done, ending as it does.
fn temporary_name(destination: &Path, tag: &str) -> String {
    let stem = destination
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "export".to_owned());
    match destination.extension() {
        Some(extension) => format!(".{stem}{tag}.part.{}", extension.to_string_lossy()),
        None => format!(".{stem}{tag}.part"),
    }
}

/// Puts what was written to `temporary` at `destination`, and leaves
/// nothing behind where it cannot.
pub(crate) fn put_in_place(temporary: &Path, destination: &Path) -> std::io::Result<()> {
    let moved = std::fs::rename(temporary, destination).or_else(|error| {
        if temporary.parent() == destination.parent() {
            return Err(error);
        }
        // From the temporary files, perhaps on another disk.
        std::fs::copy(temporary, destination)?;
        let _ = std::fs::remove_file(temporary);
        Ok(())
    });
    if moved.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    moved
}

/// The encoders to try for `format` on this system, best first: the
/// graphics cards' APIs, then the processor's.
pub(crate) fn candidates(format: Format) -> Vec<Encoder> {
    let hardware: &[&str] = match format {
        Format::H264 if cfg!(target_vendor = "apple") => &["h264_videotoolbox"],
        Format::H264 if cfg!(target_os = "android") => &["h264_mediacodec"],
        Format::H264 if cfg!(windows) => &["h264_nvenc", "h264_amf", "h264_qsv"],
        Format::H264 => &["h264_nvenc", "h264_vaapi", "h264_qsv"],
        Format::Hevc if cfg!(target_vendor = "apple") => &["hevc_videotoolbox"],
        Format::Hevc if cfg!(target_os = "android") => &["hevc_mediacodec"],
        Format::Hevc if cfg!(windows) => &["hevc_nvenc", "hevc_amf", "hevc_qsv"],
        Format::Hevc => &["hevc_nvenc", "hevc_vaapi", "hevc_qsv"],
        Format::Av1 if cfg!(target_vendor = "apple") => &[],
        Format::Av1 if cfg!(target_os = "android") => &["av1_mediacodec"],
        Format::Av1 if cfg!(windows) => &["av1_nvenc", "av1_amf", "av1_qsv"],
        Format::Av1 => &["av1_nvenc", "av1_vaapi", "av1_qsv"],
        Format::Gif | Format::Sound(_) => &[],
    };
    let software: &[&str] = match format {
        Format::H264 => &["libx264"],
        Format::Hevc => &["libx265"],
        Format::Av1 => &["libsvtav1", "libaom-av1"],
        Format::Gif if gif_parts() => &["gif"],
        Format::Gif | Format::Sound(_) => &[],
    };
    hardware
        .iter()
        .map(|name| Encoder {
            name,
            hardware: true,
        })
        .chain(software.iter().map(|name| Encoder {
            name,
            hardware: false,
        }))
        .collect()
}

/// Whether this system's FFmpeg has what a GIF needs besides its
/// encoder: the muxer, and the filters making its palette.
fn gif_parts() -> bool {
    crate::init();
    ffi::has_muxer("gif")
        && ffmpeg::filter::find("palettegen").is_some()
        && ffmpeg::filter::find("paletteuse").is_some()
}

/// The encoder an export to `format` of `size` pictures would use, on a
/// graphics card only when `hardware` allows, or on a Mac or phone when nothing
/// else encodes the format: the first that opens, as
/// cards have sizes they cannot encode, in ten bits for `hdr` pictures.
/// Asking again gives the answer found the first time.
pub fn encoder(format: Format, size: (u32, u32), hdr: bool, hardware: bool) -> Option<Encoder> {
    /// The encoder found for each format, size and depth, with or
    /// without graphics cards.
    type Found = HashMap<(Format, (u32, u32), bool, bool), Option<Encoder>>;
    static FOUND: Mutex<Option<Found>> = Mutex::new(None);
    let key = (format, size, hdr, hardware);
    if let Some(found) = FOUND
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .and_then(|found| found.get(&key))
    {
        return *found;
    }
    crate::init();
    let picture = Picture {
        width: size.0.max(2),
        height: size.1.max(2),
        rate: ffmpeg::Rational::new(30, 1),
        time_base: ffmpeg::Rational::new(1, 30),
        ten_bit: hdr,
        live: false,
    };
    let opens = |candidate: &Encoder| {
        open_video(*candidate, format, &picture, Colors::Unknown, false).is_some()
    };
    let (cards, processor): (Vec<_>, Vec<_>) = candidates(format)
        .into_iter()
        .partition(|candidate| candidate.hardware);
    let chosen = if hardware {
        cards.into_iter().chain(processor).find(opens)
    } else {
        // An FFmpeg without x264 and x265 leaves a Mac or a phone only its
        // own encoders, which are better than none.
        processor
            .into_iter()
            .chain(
                cards
                    .into_iter()
                    .filter(|_| cfg!(any(target_vendor = "apple", target_os = "android"))),
            )
            .find(opens)
    };
    FOUND
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_with(HashMap::new)
        .insert(key, chosen);
    chosen
}

/// What a picture encoder is opened for.
#[derive(Clone, Copy)]
pub(crate) struct Picture {
    pub width: u32,
    pub height: u32,
    pub rate: ffmpeg::Rational,
    pub time_base: ffmpeg::Rational,
    pub ten_bit: bool,
    /// Pictures come as they happen, as a screen's, and are encoded as
    /// fast: software encoders take their quick presets.
    pub live: bool,
}

/// Where an encoder's colors come from.
#[derive(Clone, Copy)]
pub(crate) enum Colors<'a> {
    /// A file's stream's.
    Stream(&'a ffmpeg::format::stream::Stream<'a>),
    /// A screen's: sRGB, made BT.709 video.
    Screen,
    /// A camera's, made BT.709 video.
    Camera,
    Unknown,
}

/// An opened picture encoder: the pixel format it takes from memory, and
/// the graphics memory pictures go through first when it needs that.
pub(crate) struct VideoEncoder {
    pub encoder: ffmpeg::encoder::video::Encoder,
    pub format: Pixel,
    pub frames: Option<ffi::HardwareFrames>,
}

/// Opens `candidate` for `picture`, as an encoder of `format`, with
/// `colors`. None when it is not there or will not open.
pub(crate) fn open_video(
    candidate: Encoder,
    format: Format,
    picture: &Picture,
    colors: Colors<'_>,
    global_header: bool,
) -> Option<VideoEncoder> {
    if global_header && candidate.name.ends_with("_mediacodec") {
        // For the header, FFmpeg has Android's encoder take a picture and
        // end, then flushes it to start again; some say again that they
        // ended, and take no more. So one is opened for its header alone,
        // and another for the pictures.
        let header = ffi::encoder_extradata(
            &open_encoder(candidate, format, picture, colors, true)?.encoder,
        );
        let mut opened = open_encoder(candidate, format, picture, colors, false)?;
        if let Some(header) = header {
            ffi::set_encoder_extradata(&mut opened.encoder, &header);
        }
        return Some(opened);
    }
    open_encoder(candidate, format, picture, colors, global_header)
}

fn open_encoder(
    candidate: Encoder,
    format: Format,
    picture: &Picture,
    colors: Colors<'_>,
    global_header: bool,
) -> Option<VideoEncoder> {
    let codec = ffmpeg::encoder::find_by_name(candidate.name)?;
    let formats: Vec<Pixel> = codec
        .video()
        .ok()?
        .formats()
        .map(Iterator::collect)
        .unwrap_or_default();
    let through_memory = formats.contains(&Pixel::VAAPI);
    // Ten bits where the picture has them and the encoder takes them.
    let wanted: &[Pixel] = if format == Format::Gif {
        &[Pixel::PAL8]
    } else if picture.ten_bit && format != Format::H264 {
        &[
            Pixel::P010LE,
            Pixel::YUV420P10LE,
            Pixel::NV12,
            Pixel::YUV420P,
        ]
    } else {
        &[Pixel::NV12, Pixel::YUV420P]
    };
    let pixel = if through_memory {
        wanted[0]
    } else {
        *wanted.iter().find(|pixel| formats.contains(pixel))?
    };
    let mut context = ffmpeg::codec::Context::new_with_codec(codec);
    if let Colors::Stream(stream) = colors {
        ffi::copy_colors(stream, &mut context);
    }
    let mut encoder = context.encoder().video().ok()?;
    if matches!(colors, Colors::Screen | Colors::Camera) {
        use ffmpeg::util::color::{Primaries, Range, Space, TransferCharacteristic};
        encoder.set_colorspace(Space::BT709);
        encoder.set_color_range(Range::MPEG);
        encoder.set_color_primaries(Primaries::BT709);
        encoder.set_color_transfer_characteristic(if matches!(colors, Colors::Screen) {
            TransferCharacteristic::IEC61966_2_1
        } else {
            TransferCharacteristic::BT709
        });
    }
    encoder.set_width(picture.width);
    encoder.set_height(picture.height);
    encoder.set_format(pixel);
    encoder.set_time_base(picture.time_base);
    encoder.set_frame_rate(Some(picture.rate));
    encoder.set_aspect_ratio(ffmpeg::Rational::new(1, 1));
    if global_header {
        encoder.set_flags(ffmpeg::codec::Flags::GLOBAL_HEADER);
    }
    let frames = if through_memory {
        Some(ffi::HardwareFrames::vaapi(
            &mut encoder,
            picture.width,
            picture.height,
            pixel,
        )?)
    } else {
        None
    };
    if candidate.name.ends_with("_mediacodec") {
        // Android counts key pictures in whole seconds: every other one.
        let rate = f64::from(picture.rate).max(1.0);
        encoder.set_gop((rate * 2.0).ceil() as u32);
    }
    let (options, bit_rate) = quality(candidate.name, format, picture);
    if let Some(bit_rate) = bit_rate {
        encoder.set_bit_rate(bit_rate);
        encoder.set_max_bit_rate(bit_rate * 2);
    }
    // A graphics card's encoder starts its driver as it opens.
    let encoder = {
        let _starting = ffi::driver_starting();
        encoder.open_as_with(codec, options).ok()?
    };
    Some(VideoEncoder {
        encoder,
        format: pixel,
        frames,
    })
}

/// How each encoder is asked for good quality at a reasonable size: its
/// options, and the bit rate for those that need one.
fn quality(
    name: &str,
    format: Format,
    picture: &Picture,
) -> (ffmpeg::Dictionary<'static>, Option<usize>) {
    let mut options = ffmpeg::Dictionary::new();
    // Bits a pixel takes for good quality, about.
    let per_pixel = match format {
        Format::H264 => 0.1,
        Format::Hevc => 0.065,
        _ => 0.05,
    };
    let pixels = f64::from(picture.width) * f64::from(picture.height);
    let estimate = ((pixels * f64::from(picture.rate) * per_pixel) as usize).max(1_000_000);
    // A level of quality where each encoder counts it, lower better.
    let level = match format {
        Format::H264 => 21,
        Format::Hevc => 24,
        _ => 30,
    };
    let mut bit_rate = None;
    let live = picture.live;
    if name.ends_with("_nvenc") {
        options.set("preset", "p5");
        options.set("tune", "hq");
        options.set("rc", "vbr");
        options.set("cq", &level.to_string());
        options.set("b", "0");
    } else if name.ends_with("_amf") {
        options.set("quality", if live { "balanced" } else { "quality" });
        options.set("rc", "qvbr");
        options.set("qvbr_quality_level", &level.to_string());
        bit_rate = Some(estimate);
    } else if name.ends_with("_qsv") {
        options.set("preset", if live { "veryfast" } else { "medium" });
        options.set("global_quality", &level.to_string());
    } else if name.ends_with("_vaapi") {
        options.set("rc_mode", "QVBR");
        options.set("global_quality", &level.to_string());
        bit_rate = Some(estimate);
    } else if name.ends_with("_mediacodec") {
        options.set("bitrate_mode", "vbr");
        bit_rate = Some(estimate);
    } else if name.ends_with("_videotoolbox") {
        if live {
            options.set("realtime", "1");
        }
        bit_rate = Some(estimate);
    } else {
        match name {
            "libx264" => {
                options.set("preset", if live { "veryfast" } else { "medium" });
                options.set("crf", "20");
            }
            "libx265" => {
                options.set("preset", if live { "ultrafast" } else { "fast" });
                options.set("crf", "23");
                options.set("x265-params", "log-level=error");
            }
            "libsvtav1" => {
                options.set("preset", if live { "12" } else { "8" });
                options.set("crf", "32");
            }
            "libaom-av1" => {
                options.set("cpu-used", if live { "10" } else { "6" });
                if live {
                    options.set("usage", "realtime");
                }
                options.set("crf", "32");
                options.set("row-mt", "1");
                options.set("b", "0");
            }
            _ => {}
        }
    }
    (options, bit_rate)
}

/// The size pictures come out at: the file's, `aspect` wide for each
/// unit tall, turned as `transform` says, its shorter side made `lines`
/// long when that is shorter, in even numbers of pixels.
pub fn output_size(
    (width, height): (u32, u32),
    aspect: f64,
    transform: Transform,
    lines: Option<u32>,
) -> (u32, u32) {
    let shown_width = if aspect.is_finite() && aspect > 0.0 {
        f64::from(height) * aspect
    } else {
        f64::from(width)
    };
    let (mut across, mut down) = (shown_width, f64::from(height));
    if transform.turns % 2 == 1 {
        std::mem::swap(&mut across, &mut down);
    }
    let shorter = across.min(down);
    if let Some(lines) = lines
        && f64::from(lines) < shorter
        && shorter > 0.0
    {
        let scale = f64::from(lines) / shorter;
        across *= scale;
        down *= scale;
    }
    let even = |size: f64| ((size / 2.0).round() as u32 * 2).max(2);
    (even(across), even(down))
}

/// The filters that turn, flip and size pictures for the encoder.
pub(crate) fn picture_filters(transform: Transform, size: (u32, u32), format: Pixel) -> String {
    let mut filters = Vec::new();
    if transform.mirrored {
        filters.push("hflip".to_owned());
    }
    match transform.turns % 4 {
        1 => filters.push("transpose=clock".to_owned()),
        2 => filters.push("hflip,vflip".to_owned()),
        3 => filters.push("transpose=cclock".to_owned()),
        _ => {}
    }
    filters.push(format!("scale={}:{}:flags=bicubic", size.0, size.1));
    filters.push(encoder_filters(format));
    filters.join(",")
}

/// The last filters before an encoder taking `format`: square pixels in
/// that format, or for a palette, in the colors [`Palette`] takes.
pub(crate) fn encoder_filters(format: Pixel) -> String {
    if format == Pixel::PAL8 {
        return "setsar=1,format=bgra".to_owned();
    }
    format!(
        "format={},setsar=1",
        format
            .descriptor()
            .map_or("yuv420p", |descriptor| descriptor.name())
    )
}

/// How a GIF's pictures are mapped to its palette: ordered dithering,
/// which stays put from one picture to the next, so the gif encoder can
/// leave out what has not changed.
const GIF_DITHER: &str = "paletteuse=dither=bayer:bayer_scale=3";

/// One palette for a whole GIF, which keeps it smaller than a palette
/// for each picture. The edit is read twice: the first time gathers the
/// colors of every picture, the second maps each picture to the palette
/// made from them.
pub(crate) struct Palette {
    graph: Option<ffmpeg::filter::Graph>,
    made: Option<ffmpeg::frame::Video>,
}

impl Palette {
    pub fn new() -> Self {
        Self {
            graph: None,
            made: None,
        }
    }

    /// Takes a picture, in `base`: while gathering, only its colors;
    /// after, it hands back the pictures mapped to the palette so far.
    pub fn take(
        &mut self,
        frame: &ffmpeg::frame::Video,
        base: ffmpeg::Rational,
    ) -> Result<Vec<ffmpeg::frame::Video>, ExportError> {
        if self.graph.is_none() {
            self.graph = Some(self.build(frame, base)?);
        }
        if let Some(graph) = &mut self.graph
            && let Some(mut source) = graph.get("in")
        {
            source.source().add(frame).map_err(failed)?;
        }
        if self.made.is_none() {
            return Ok(Vec::new());
        }
        Ok(self.ready())
    }

    /// Ends a reading of the edit: the first makes the palette, and the
    /// second hands back the last pictures mapped to it.
    pub fn end(&mut self) -> Result<Vec<ffmpeg::frame::Video>, ExportError> {
        if let Some(graph) = &mut self.graph
            && let Some(mut source) = graph.get("in")
        {
            let _ = source.source().flush();
        }
        if self.made.is_some() {
            let ready = self.ready();
            self.graph = None;
            return Ok(ready);
        }
        let Some(mut graph) = self.graph.take() else {
            return Ok(Vec::new());
        };
        let mut palette = ffmpeg::frame::Video::empty();
        let made = graph
            .get("out")
            .is_some_and(|mut sink| sink.sink().frame(&mut palette).is_ok());
        if !made {
            return Err(failed("no palette was made for the GIF"));
        }
        self.made = Some(palette);
        Ok(Vec::new())
    }

    /// Whether the palette is made, and pictures are now encoded.
    pub fn is_made(&self) -> bool {
        self.made.is_some()
    }

    fn ready(&mut self) -> Vec<ffmpeg::frame::Video> {
        let mut ready = Vec::new();
        let Some(graph) = &mut self.graph else {
            return ready;
        };
        let mut mapped = ffmpeg::frame::Video::empty();
        while let Some(mut sink) = graph.get("out")
            && sink.sink().frame(&mut mapped).is_ok()
        {
            ready.push(std::mem::replace(
                &mut mapped,
                ffmpeg::frame::Video::empty(),
            ));
        }
        ready
    }

    /// The graph gathering colors, or once the palette is made, the one
    /// mapping pictures like `frame` to it.
    fn build(
        &self,
        frame: &ffmpeg::frame::Video,
        base: ffmpeg::Rational,
    ) -> Result<ffmpeg::filter::Graph, ExportError> {
        let source = |width: u32, height: u32| {
            format!(
                "video_size={width}x{height}:pix_fmt=bgra:time_base={}/{}:pixel_aspect=1/1",
                base.numerator(),
                base.denominator().max(1),
            )
        };
        let mut graph = ffmpeg::filter::Graph::new();
        let buffer = ffmpeg::filter::find("buffer").ok_or_else(|| failed("no buffer filter"))?;
        let sink =
            ffmpeg::filter::find("buffersink").ok_or_else(|| failed("no buffersink filter"))?;
        graph
            .add(&buffer, "in", &source(frame.width(), frame.height()))
            .map_err(failed)?;
        graph.add(&sink, "out", "").map_err(failed)?;
        let Some(palette) = &self.made else {
            graph
                .output("in", 0)
                .and_then(|parser| parser.input("out", 0))
                .and_then(|parser| parser.parse("palettegen=stats_mode=full"))
                .map_err(failed)?;
            graph.validate().map_err(failed)?;
            return Ok(graph);
        };
        graph
            .add(
                &buffer,
                "palette",
                &source(palette.width(), palette.height()),
            )
            .map_err(failed)?;
        graph
            .output("in", 0)
            .and_then(|parser| parser.output("palette", 0))
            .and_then(|parser| parser.input("out", 0))
            .and_then(|parser| parser.parse(&format!("[in][palette]{GIF_DITHER}[out]")))
            .map_err(failed)?;
        graph.validate().map_err(failed)?;
        // The palette holds from the first picture on.
        let mut palette = palette.clone();
        palette.set_pts(frame.pts());
        if let Some(mut source) = graph.get("palette") {
            source.source().add(&palette).map_err(failed)?;
            let _ = source.source().flush();
        }
        Ok(graph)
    }
}

/// Encodes `frame` and writes what the encoder has ready as stream
/// `index`, each packet lasting `duration` where it does not say; a GIF's
/// pictures go through its palette first.
pub(crate) fn encode(
    encoder: &mut VideoEncoder,
    palette: Option<&mut Palette>,
    frame: ffmpeg::frame::Video,
    output: &mut Output,
    (index, duration): (usize, i64),
) -> Result<(), ExportError> {
    let base = encoder.encoder.time_base();
    let frames = match palette {
        Some(palette) => palette.take(&frame, base)?,
        None => vec![frame],
    };
    for frame in frames {
        send(encoder, frame, output, (index, duration))?;
    }
    Ok(())
}

/// Lets the last pictures out of a GIF's palette, then the encoder.
pub(crate) fn finish(
    encoder: &mut VideoEncoder,
    palette: Option<&mut Palette>,
    output: &mut Output,
    (index, duration): (usize, i64),
) -> Result<(), ExportError> {
    if let Some(palette) = palette {
        for frame in palette.end()? {
            send(encoder, frame, output, (index, duration))?;
        }
    }
    let _ = encoder.encoder.send_eof();
    let base = encoder.encoder.time_base();
    output.drain(&mut encoder.encoder, index, base, duration)
}

fn send(
    encoder: &mut VideoEncoder,
    frame: ffmpeg::frame::Video,
    output: &mut Output,
    (index, duration): (usize, i64),
) -> Result<(), ExportError> {
    let frame = match &encoder.frames {
        Some(frames) => frames
            .upload(&frame)
            .ok_or_else(|| failed("copying a picture to the graphics card"))?,
        None => frame,
    };
    encoder.encoder.send_frame(&frame).map_err(failed)?;
    let base = encoder.encoder.time_base();
    output.drain(&mut encoder.encoder, index, base, duration)
}

/// Leaves out pictures closer together than a GIF holds: of those in each
/// `spacing` seconds of the edited time, it keeps the first that is half a
/// slot or more past the last one kept, and never two in one tick of the
/// gif muxer.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Thinning {
    pub spacing: f64,
    /// Part of a slot each time is moved on by, so one rounded down a
    /// little still reaches the slot it starts.
    lead: f64,
    last: Option<i64>,
    last_at: Option<f64>,
    last_tick: Option<i64>,
}

impl Thinning {
    /// For pictures about `frame_duration` apart, made at most `rate` a
    /// second.
    pub fn new(frame_duration: f64, rate: u32) -> Self {
        let spacing = 1.0 / f64::from(rate.max(1));
        Self {
            spacing,
            lead: (0.25 * frame_duration / spacing).clamp(1e-6, 0.25),
            last: None,
            last_at: None,
            last_tick: None,
        }
    }

    fn slot(&self, at: f64) -> i64 {
        (at / self.spacing + self.lead).floor() as i64
    }

    /// Whether the picture at `at` seconds is past the last one's slot,
    /// which it must be to be kept.
    pub fn may_keep(&self, at: f64) -> bool {
        self.last.is_none_or(|last| self.slot(at) > last)
    }

    /// Whether to keep the picture at `at` seconds, encoded at `pts` in
    /// `base`.
    pub fn keep(&mut self, at: f64, pts: i64, base: ffmpeg::Rational) -> bool {
        use ffmpeg::Rescale;
        let tick = pts.rescale(base, GIF_TICK);
        if !self.may_keep(at)
            || self
                .last_at
                .is_some_and(|last| at - last < self.spacing / 2.0)
            || self.last_tick.is_some_and(|last| tick <= last)
        {
            return false;
        }
        self.last = Some(self.slot(at));
        self.last_at = Some(at);
        self.last_tick = Some(tick);
        true
    }

    /// How long the last picture shows, as long as one slot at least.
    pub fn shown_for(&self, frame_duration: f64) -> f64 {
        self.spacing.max(frame_duration)
    }
}

/// The output's streams, as each is fed.
pub(crate) struct Output {
    pub context: ffmpeg::format::context::Output,
    /// Packets to write, through `interleaved` order.
    pub packet: ffmpeg::Packet,
    /// Bytes of packets written.
    pub written: u64,
}

impl Output {
    /// Takes every packet `encoder` has ready and writes it as stream
    /// `index`, from `time_base` to the stream's. Packets that do not
    /// say how long they last get `duration`, as an encoder's last ones
    /// may not, which would leave out the last picture.
    pub fn drain(
        &mut self,
        encoder: &mut ffmpeg::encoder::Encoder,
        index: usize,
        time_base: ffmpeg::Rational,
        duration: i64,
    ) -> Result<(), ExportError> {
        let stream_base = self
            .context
            .stream(index)
            .map_or(time_base, |stream| stream.time_base());
        loop {
            match encoder.receive_packet(&mut self.packet) {
                Ok(()) => {}
                Err(
                    ffmpeg::Error::Eof
                    | ffmpeg::Error::Other {
                        errno: ffmpeg::error::EAGAIN,
                    },
                ) => break,
                Err(error) => return Err(failed(error)),
            }
            if self.packet.duration() <= 0 {
                self.packet.set_duration(duration);
            }
            self.written += self.packet.size() as u64;
            self.packet.set_stream(index);
            self.packet.rescale_ts(time_base, stream_base);
            self.packet
                .write_interleaved(&mut self.context)
                .map_err(failed)?;
        }
        Ok(())
    }
}

pub(crate) fn failed(error: impl std::fmt::Display) -> ExportError {
    ExportError::Failed(error.to_string())
}

/// The picture's side of an export.
struct VideoSide {
    stream: usize,
    chosen: Encoder,
    decoder: crate::trial::TriedDecoder,
    time_base: ffmpeg::Rational,
    downloads: ffi::Downloads,
    encoder: VideoEncoder,
    output: usize,
    graph: Option<ffmpeg::filter::Graph>,
    filters: String,
    frame_duration: f64,
    thinning: Option<Thinning>,
    palette: Option<Palette>,
    last: Option<f64>,
}

/// The sound's side of an export.
struct AudioSide {
    stream: usize,
    decoder: ffmpeg::decoder::Audio,
    time_base: ffmpeg::Rational,
    encoder: ffmpeg::encoder::audio::Encoder,
    output: usize,
    graph: Option<ffmpeg::filter::Graph>,
    /// The file's time the next sound starts at, for frames without one.
    cursor: Option<f64>,
}

/// Runs `job`, writing to `temporary`.
fn run(
    job: &Job,
    temporary: &Path,
    stop: &AtomicBool,
    events: &dyn Fn(ExportEvent),
) -> Result<(), ExportError> {
    if same_file(&job.source, &job.destination) {
        return Err(ExportError::Failed(
            "a file cannot be exported over itself".to_owned(),
        ));
    }
    // Pictures or sound from other files, and filters, are read apart.
    if let Some(edit) = job
        .edit
        .as_deref()
        .filter(|edit| edit.is_mixed() || edit.is_filtered())
    {
        return crate::mix::run(job, edit, temporary, stop, events);
    }
    let mut input = ffmpeg::format::input(&job.source).map_err(failed)?;
    let start = ffi::start_time(&input);
    let info = MediaInfo::read(&input);
    let duration = info.duration.map_or(0.0, |duration| duration.as_secs_f64());
    let (spans, total, transform) = match &job.edit {
        Some(edit) => (edit.spans(), edit.duration(), edit.transform()),
        None => (vec![Span::WHOLE], duration, Transform::default()),
    };
    let sound_alone = match job.format {
        Format::Sound(sound) => Some(sound),
        _ => None,
    };
    let video_stream = job.video.filter(|_| sound_alone.is_none()).filter(|index| {
        info.video
            .iter()
            .any(|track| track.track.index == *index && !track.cover)
    });
    let audio_stream = job
        .audio
        .filter(|_| job.format.has_sound())
        .filter(|index| info.audio.iter().any(|track| track.track.index == *index));
    if video_stream.is_none() && audio_stream.is_none() {
        return Err(ExportError::Failed("nothing to export".to_owned()));
    }

    let mut context = ffmpeg::format::output_as(&temporary, container(job)).map_err(failed)?;
    let global_header = context
        .format()
        .flags()
        .contains(ffmpeg::format::Flags::GLOBAL_HEADER);
    context.set_metadata(input.metadata().to_owned());

    let mut video = match video_stream {
        Some(index) => Some(video_side(
            &input,
            &info,
            index,
            job,
            transform,
            &mut context,
            global_header,
        )?),
        None => None,
    };
    // Sound with a picture is AAC.
    let sound = sound_alone.unwrap_or(Sound::Aac);
    let quality = job
        .quality
        .filter(|_| sound_alone.is_some())
        .unwrap_or(match sound {
            Sound::Aac => 192,
            other => other.usual_quality(),
        });
    let mut audio = match audio_stream {
        Some(index) => Some(audio_side(
            &input,
            &info,
            index,
            (sound, quality),
            &mut context,
            global_header,
        )?),
        None => None,
    };
    let mut header = ffmpeg::Dictionary::new();
    header.set("movflags", "+faststart");
    context.write_header_with(header).map_err(failed)?;
    events(ExportEvent::Started(video.as_ref().map(|side| side.chosen)));
    let mut output = Output {
        context,
        packet: ffmpeg::Packet::empty(),
        written: 0,
    };

    let mut packet = ffmpeg::Packet::empty();
    let mut reported = Instant::now();
    // A GIF reads the edit twice, the first time for its palette.
    let readings = if video.as_ref().is_some_and(VideoSide::gathering) {
        2
    } else {
        1
    };
    debug_assert!(
        readings == 1 || audio.is_none(),
        "sound would be read twice"
    );
    for reading in 0..readings {
        if reading > 0 {
            if let Some(side) = &mut video {
                side.gathered(&mut output)?;
            }
            input = ffmpeg::format::input(&job.source).map_err(failed)?;
        }
        let mut done = 0.0;
        for span in &spans {
            if span.from.is_finite() {
                let timestamp = ((span.from + start) * f64::from(ffmpeg::ffi::AV_TIME_BASE)) as i64;
                input.seek(timestamp, ..timestamp).map_err(failed)?;
            }
            let playing: Vec<usize> = video
                .iter()
                .map(|side| side.stream)
                .chain(audio.iter().map(|side| side.stream))
                .collect();
            let mut passed: Vec<usize> = Vec::new();
            loop {
                if stop.load(Ordering::Relaxed) {
                    return Err(ExportError::Cancelled);
                }
                match packet.read(&mut input) {
                    Ok(()) => {}
                    Err(ffmpeg::Error::Eof) => break,
                    Err(ffmpeg::Error::InvalidData) => continue,
                    Err(error) => return Err(failed(error)),
                }
                let index = packet.stream();
                if !playing.contains(&index) {
                    continue;
                }
                // Past the part's end, as the player reads it.
                if let Some((seconds, decoding)) = order(&input, &packet, start) {
                    let margin = if decoding { 0.0 } else { 1.0 };
                    if seconds >= span.to + margin {
                        if seconds >= span.to + 3.0 {
                            passed = playing.clone();
                        } else if !passed.contains(&index) {
                            passed.push(index);
                        }
                        if playing.iter().all(|stream| passed.contains(stream)) {
                            break;
                        }
                        continue;
                    }
                }
                if let Some(side) = video.as_mut().filter(|side| side.stream == index) {
                    if side.decoder.send_packet(&packet).is_ok() {
                        side.receive(span, start, &mut output, &mut done)?;
                    }
                } else if let Some(side) = audio.as_mut().filter(|side| side.stream == index)
                    && side.decoder.send_packet(&packet).is_ok()
                {
                    side.receive(span, start, &mut output, &mut done)?;
                }
                if reported.elapsed() >= Duration::from_millis(250) && total > 0.0 {
                    reported = Instant::now();
                    let read = (reading as f64 + done / total) / readings as f64;
                    events(ExportEvent::Progress(read.clamp(0.0, 1.0)));
                }
            }
            // What the decoders still hold of this part.
            if let Some(side) = &mut video {
                let _ = side.decoder.send_eof();
                side.receive(span, start, &mut output, &mut done)?;
                side.decoder.flush();
                side.last = None;
            }
            if let Some(side) = &mut audio {
                let _ = side.decoder.send_eof();
                side.receive(span, start, &mut output, &mut done)?;
                side.decoder.flush();
                side.cursor = None;
            }
        }
    }
    if let Some(side) = &mut video {
        side.finish(&mut output)?;
    }
    if let Some(side) = &mut audio {
        side.finish(&mut output)?;
    }
    output.context.write_trailer().map_err(failed)?;
    events(ExportEvent::Progress(1.0));
    Ok(())
}

/// Whether two paths name the same file.
pub(crate) fn same_file(first: &Path, second: &Path) -> bool {
    match (first.canonicalize(), second.canonicalize()) {
        (Ok(first), Ok(second)) => first == second,
        _ => first == second,
    }
}

/// FFmpeg's muxer for a file named `path`, by its ending: MP4 when it has
/// none it knows.
pub(crate) fn muxer(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .map(|extension| extension.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "mov" => "mov",
        "m4a" => "ipod",
        "mkv" | "mka" => "matroska",
        "webm" => "webm",
        _ => "mp4",
    }
}

/// FFmpeg's muxer for what `job` makes: its format's, where only one
/// holds it, else by the file's ending.
pub(crate) fn container(job: &Job) -> &'static str {
    match job.format {
        Format::Sound(sound) => sound.muxer(),
        Format::Gif => "gif",
        _ => muxer(&job.destination),
    }
}

/// Where `packet` comes in the file's time, by its decoding time where
/// it has one, which is in order, else its presentation time; and which.
fn order(
    input: &ffmpeg::format::context::Input,
    packet: &ffmpeg::Packet,
    start: f64,
) -> Option<(f64, bool)> {
    let time_base = input.stream(packet.stream())?.time_base();
    let (time, decoding) = match packet.dts() {
        Some(dts) => (dts, true),
        None => (packet.pts()?, false),
    };
    Some((info::seconds(time, time_base)? - start, decoding))
}

/// A picture encoder opened for an export, and its stream in the output.
pub(crate) struct PictureOut {
    pub chosen: Encoder,
    pub encoder: VideoEncoder,
    pub output: usize,
    pub size: (u32, u32),
    pub frame_duration: f64,
    /// For a format holding fewer pictures a second than the file, which
    /// to leave out.
    pub thinning: Option<Thinning>,
    /// A GIF's one palette.
    pub palette: Option<Palette>,
    /// How the stream's pictures are turned: the edit's way after their
    /// own.
    pub shown: Transform,
}

/// Opens an encoder for the pictures of stream `index`, turned as
/// `transform` says, and adds its stream to the output.
pub(crate) fn picture_out(
    input: &ffmpeg::format::context::Input,
    info: &MediaInfo,
    index: usize,
    job: &Job,
    (transform, filters): (Transform, Option<&str>),
    context: &mut ffmpeg::format::context::Output,
    global_header: bool,
) -> Result<PictureOut, ExportError> {
    let stream = input
        .stream(index)
        .ok_or_else(|| failed("the picture's stream is gone"))?;
    let track = info
        .video
        .iter()
        .find(|track| track.track.index == index)
        .ok_or_else(|| failed("the picture's stream is gone"))?;
    let (width, height, aspect) = (track.width.max(1), track.height.max(1), track.aspect);
    let hdr = track.hdr;
    let own = ffi::quarter_turns(&stream);
    let shown = transform.after_turns(own);
    // Filters over the whole movie, as a crop, make its size theirs; they
    // see the picture upright, so only the edit's turns come after.
    let filtered = filters.and_then(|chain| {
        crate::filter::picture_size(
            chain,
            own,
            crate::filter::PictureInput {
                width,
                height,
                format: Pixel::YUV420P,
                sample: (1, 1),
                rate: None,
            },
        )
    });
    let size = match filtered {
        Some((across, down, (sample_across, sample_down))) if across > 0 && down > 0 => {
            let sample = if sample_across > 0 && sample_down > 0 {
                f64::from(sample_across) / f64::from(sample_down)
            } else {
                1.0
            };
            let aspect = f64::from(across) * sample / f64::from(down);
            output_size((across, down), aspect, transform, job.lines)
        }
        _ => output_size((width, height), aspect, shown, job.lines),
    };
    let rate = Some(stream.avg_frame_rate())
        .filter(|rate| rate.numerator() > 0 && rate.denominator() > 0)
        .unwrap_or_else(|| ffmpeg::Rational::new(30, 1));
    let picture = Picture {
        width: size.0,
        height: size.1,
        rate,
        time_base: stream.time_base(),
        ten_bit: ffi::bit_depth(&stream) > 8,
        live: false,
    };
    // A card that will not take ten bits encodes eight, unless the
    // picture is HDR, which needs them.
    let eight_bit = Picture {
        ten_bit: false,
        ..picture
    };
    let encoder = candidates(job.format)
        .into_iter()
        .filter(|candidate| job.hardware || !candidate.hardware)
        .find_map(|candidate| {
            let open = |picture: &Picture| {
                open_video(
                    candidate,
                    job.format,
                    picture,
                    Colors::Stream(&stream),
                    global_header,
                )
            };
            open(&picture)
                .or_else(|| {
                    (candidate.hardware && picture.ten_bit && !hdr)
                        .then(|| open(&eight_bit))
                        .flatten()
                })
                .map(|opened| (candidate, opened))
        });
    let Some((candidate, encoder)) = encoder else {
        return Err(failed("no encoder for this format opens"));
    };
    let codec = ffmpeg::encoder::find_by_name(candidate.name)
        .ok_or_else(|| failed("the encoder is gone"))?;
    let mut out = context.add_stream(codec).map_err(failed)?;
    out.set_parameters(&encoder.encoder);
    out.set_time_base(picture.time_base);
    if job.format == Format::Hevc {
        ffi::set_codec_tag(&mut out, b"hvc1");
    }
    let frame_duration = 1.0 / f64::from(rate).max(1.0);
    Ok(PictureOut {
        chosen: candidate,
        encoder,
        output: out.index(),
        size,
        frame_duration,
        thinning: (job.format == Format::Gif).then(|| Thinning::new(frame_duration, GIF_RATE)),
        palette: (job.format == Format::Gif).then(Palette::new),
        shown,
    })
}

/// Sets up the picture's side: its decoder, an encoder that opens, and
/// its stream in the output.
fn video_side(
    input: &ffmpeg::format::context::Input,
    info: &MediaInfo,
    index: usize,
    job: &Job,
    transform: Transform,
    context: &mut ffmpeg::format::context::Output,
    global_header: bool,
) -> Result<VideoSide, ExportError> {
    let out = picture_out(
        input,
        info,
        index,
        job,
        (transform, None),
        context,
        global_header,
    )?;
    let (decoder, time_base, _) =
        crate::decode::video_decoder(input, index, job.hardware).map_err(failed)?;
    let filters = picture_filters(out.shown, out.size, out.encoder.format);
    Ok(VideoSide {
        stream: index,
        chosen: out.chosen,
        decoder,
        time_base,
        downloads: ffi::Downloads::default(),
        encoder: out.encoder,
        output: out.output,
        graph: None,
        filters,
        frame_duration: out.frame_duration,
        thinning: out.thinning,
        palette: out.palette,
        last: None,
    })
}

impl VideoSide {
    /// Takes every picture the decoder has, keeps those within `span`, and
    /// encodes them at their place in the edited time.
    fn receive(
        &mut self,
        span: &Span,
        start: f64,
        output: &mut Output,
        done: &mut f64,
    ) -> Result<(), ExportError> {
        let mut decoded = ffmpeg::frame::Video::empty();
        while self.decoder.receive_frame(&mut decoded).is_ok() {
            let source = decoded
                .timestamp()
                .or(decoded.pts())
                .and_then(|timestamp| info::seconds(timestamp, self.time_base))
                .map(|seconds| seconds - start)
                .or_else(|| self.last.map(|last| last + self.frame_duration))
                .unwrap_or(0.0);
            self.last = Some(source);
            let middle = source + self.frame_duration / 2.0;
            if middle < span.from || middle >= span.to {
                continue;
            }
            let edited = source + span.shift;
            let base = self.encoder.encoder.time_base();
            let pts = (edited / f64::from(base)).round() as i64;
            if let Some(thinning) = &mut self.thinning
                && !thinning.keep(edited, pts, base)
            {
                continue;
            }
            let mut frame = if ffi::is_hardware(&decoded) {
                self.downloads.download(&decoded).map_err(failed)?
            } else {
                std::mem::replace(&mut decoded, ffmpeg::frame::Video::empty())
            };
            frame.set_pts(Some(pts));
            if self.graph.is_none() {
                self.graph = Some(self.build(&frame)?);
            }
            if let Some(graph) = &mut self.graph
                && let Some(mut source) = graph.get("in")
            {
                source.source().add(&frame).map_err(failed)?;
            }
            self.pull(output)?;
            *done = done.max(edited);
        }
        Ok(())
    }

    /// The filter graph for pictures like `frame`.
    fn build(&self, frame: &ffmpeg::frame::Video) -> Result<ffmpeg::filter::Graph, ExportError> {
        let mut graph = ffmpeg::filter::Graph::new();
        let base = self.encoder.encoder.time_base();
        let sample = frame.aspect_ratio();
        let sample = if sample.numerator() > 0 && sample.denominator() > 0 {
            sample
        } else {
            ffmpeg::Rational::new(1, 1)
        };
        let arguments = format!(
            "video_size={}x{}:pix_fmt={}:time_base={}/{}:pixel_aspect={}/{}",
            frame.width(),
            frame.height(),
            frame
                .format()
                .descriptor()
                .map_or("yuv420p", |descriptor| descriptor.name()),
            base.numerator(),
            base.denominator().max(1),
            sample.numerator(),
            sample.denominator(),
        );
        let buffer = ffmpeg::filter::find("buffer").ok_or_else(|| failed("no buffer filter"))?;
        let sink =
            ffmpeg::filter::find("buffersink").ok_or_else(|| failed("no buffersink filter"))?;
        graph.add(&buffer, "in", &arguments).map_err(failed)?;
        graph.add(&sink, "out", "").map_err(failed)?;
        graph
            .output("in", 0)
            .and_then(|parser| parser.input("out", 0))
            .and_then(|parser| parser.parse(&self.filters))
            .map_err(failed)?;
        graph.validate().map_err(failed)?;
        Ok(graph)
    }

    /// How long each packet lasts that does not say, in the encoder's
    /// time base.
    fn packet_duration(&self) -> i64 {
        let base = self.encoder.encoder.time_base();
        let shown_for = self.thinning.map_or(self.frame_duration, |thinning| {
            thinning.shown_for(self.frame_duration)
        });
        (shown_for / f64::from(base)).round().max(1.0) as i64
    }

    /// Encodes what the graph has ready.
    fn pull(&mut self, output: &mut Output) -> Result<(), ExportError> {
        let duration = self.packet_duration();
        let Some(graph) = &mut self.graph else {
            return Ok(());
        };
        let mut filtered = ffmpeg::frame::Video::empty();
        while let Some(mut sink) = graph.get("out")
            && sink.sink().frame(&mut filtered).is_ok()
        {
            let frame = std::mem::replace(&mut filtered, ffmpeg::frame::Video::empty());
            encode(
                &mut self.encoder,
                self.palette.as_mut(),
                frame,
                output,
                (self.output, duration),
            )?;
        }
        Ok(())
    }

    /// Lets the pictures still in the graph out.
    fn flush(&mut self, output: &mut Output) -> Result<(), ExportError> {
        if let Some(graph) = &mut self.graph
            && let Some(mut source) = graph.get("in")
        {
            let _ = source.source().flush();
        }
        self.pull(output)
    }

    /// Whether the edit is still to be read for a GIF's palette.
    fn gathering(&self) -> bool {
        self.palette
            .as_ref()
            .is_some_and(|palette| !palette.is_made())
    }

    /// Makes a GIF's palette from the pictures read, and starts again
    /// from the first picture to encode them.
    fn gathered(&mut self, output: &mut Output) -> Result<(), ExportError> {
        self.flush(output)?;
        if let Some(palette) = &mut self.palette {
            palette.end()?;
        }
        self.graph = None;
        self.last = None;
        self.thinning = self
            .thinning
            .map(|_| Thinning::new(self.frame_duration, GIF_RATE));
        Ok(())
    }

    /// Lets the last pictures out of the graph and the encoder.
    fn finish(&mut self, output: &mut Output) -> Result<(), ExportError> {
        self.flush(output)?;
        let duration = self.packet_duration();
        finish(
            &mut self.encoder,
            self.palette.as_mut(),
            output,
            (self.output, duration),
        )
    }
}

/// The sample format to encode `sound` at `quality` in, of those the
/// encoder takes, if it says.
fn sample_format(
    sound: Sound,
    quality: u32,
    takes: &[ffmpeg::format::Sample],
) -> Option<ffmpeg::format::Sample> {
    use ffmpeg::format::Sample::{F32, I16, I32};
    use ffmpeg::format::sample::Type::{Packed, Planar};
    let wanted: &[ffmpeg::format::Sample] = if !sound.lossless() {
        &[
            F32(Planar),
            F32(Packed),
            I16(Packed),
            I16(Planar),
            I32(Planar),
        ]
    } else if quality > 16 {
        &[I32(Packed), I32(Planar)]
    } else {
        &[I16(Packed), I16(Planar)]
    };
    wanted
        .iter()
        .copied()
        .find(|sample| takes.is_empty() || takes.contains(sample))
}

/// The sample rate to encode at: the file's, where the encoder takes it,
/// else 48 kHz, else the highest it takes.
fn sample_rate(file: u32, takes: &[i32]) -> u32 {
    let takes: Vec<u32> = takes
        .iter()
        .filter_map(|rate| u32::try_from(*rate).ok())
        .collect();
    if takes.is_empty() || takes.contains(&file) {
        file
    } else if takes.contains(&48000) {
        48000
    } else {
        takes.iter().copied().max().unwrap_or(48000)
    }
}

/// An encoder for `sound` at `quality`, opened for sound of `rate` Hz in
/// `channels` channels, and its codec: at the file's rate and channels
/// where the format takes them.
pub(crate) fn sound_encoder(
    (sound, quality): (Sound, u32),
    rate: u32,
    channels: u16,
    global_header: bool,
) -> Result<(ffmpeg::Codec, ffmpeg::encoder::audio::Encoder), ExportError> {
    let codec = sound
        .encoders(quality)
        .iter()
        .find_map(|name| ffmpeg::encoder::find_by_name(name))
        .ok_or_else(|| failed("no encoder for this sound format"))?;
    let audio = codec.audio().map_err(failed)?;
    let rate = sound.rate_for(quality, rate);
    // MP3 holds two channels at most.
    let most = if sound == Sound::Mp3 { 2 } else { 8 };
    let channels = channels.clamp(1, most);
    let formats: Vec<ffmpeg::format::Sample> =
        audio.formats().map(Iterator::collect).unwrap_or_default();
    let sample = sample_format(sound, quality, &formats)
        .ok_or_else(|| failed("no sample format the sound encoder takes"))?;
    let mut encoder = ffmpeg::codec::Context::new_with_codec(codec);
    if sound.lossless() {
        ffi::set_sample_bits(&mut encoder, quality);
    }
    let mut encoder = encoder.encoder().audio().map_err(failed)?;
    encoder.set_rate(rate as i32);
    encoder.set_channel_layout(ffmpeg::ChannelLayout::default(i32::from(channels)));
    encoder.set_format(sample);
    encoder.set_time_base(ffmpeg::Rational::new(1, rate as i32));
    if !sound.lossless() {
        // The quality counts for two channels.
        let per_channel = quality as usize * 1000 / 2;
        encoder.set_bit_rate(per_channel * usize::from(channels.max(2)));
    }
    if global_header {
        encoder.set_flags(ffmpeg::codec::Flags::GLOBAL_HEADER);
    }
    let encoder = encoder
        .open_as_with(codec, ffmpeg::Dictionary::new())
        .map_err(failed)?;
    Ok((codec, encoder))
}

/// The graph that turns sound of `rate` Hz, `format` and channel
/// `layout` into what `encoder` takes, in frames of the size it takes,
/// filling any gap in the timestamps; `leveled`, its level evened out
/// first, quiet passages brought up and loud ones held back.
pub(crate) fn sound_graph(
    (rate, format, layout): (u32, ffmpeg::format::Sample, &str),
    encoder: &ffmpeg::encoder::audio::Encoder,
    leveled: bool,
) -> Result<ffmpeg::filter::Graph, ExportError> {
    let mut graph = ffmpeg::filter::Graph::new();
    let arguments = format!(
        "time_base=1/{rate}:sample_rate={rate}:sample_fmt={}:channel_layout={layout}",
        format.name(),
    );
    let abuffer = ffmpeg::filter::find("abuffer").ok_or_else(|| failed("no abuffer filter"))?;
    let sink =
        ffmpeg::filter::find("abuffersink").ok_or_else(|| failed("no abuffersink filter"))?;
    graph.add(&abuffer, "in", &arguments).map_err(failed)?;
    graph.add(&sink, "out", "").map_err(failed)?;
    // Frames of a fifth of a second, over three seconds or so, up to
    // twenty times louder, peaks kept 3 dB below full, as encoders
    // overshoot a little.
    let mut filters = String::from(if leveled {
        "dynaudnorm=f=200:g=15:m=20:p=0.7,"
    } else {
        ""
    });
    filters += &format!(
        "aresample={rate}:async=1:first_pts=0,\
         aformat=sample_fmts={format}:channel_layouts={layout}",
        rate = encoder.rate(),
        format = encoder.format().name(),
        layout = ffi::default_layout(i32::from(encoder.channels())),
    );
    // In the frames the encoder takes, unless it takes any; the last one
    // short, which FFmpeg pads for encoders that need it, so lossless
    // sound ends where it does.
    let size = encoder.frame_size();
    if size > 0 {
        filters.push_str(&format!(",asetnsamples=n={size}:p=0"));
    }
    graph
        .output("in", 0)
        .and_then(|parser| parser.input("out", 0))
        .and_then(|parser| parser.parse(&filters))
        .map_err(failed)?;
    graph.validate().map_err(failed)?;
    Ok(graph)
}

/// Sets up the sound's side: its decoder, an encoder for `sound` at
/// `quality`, and its stream in the output.
fn audio_side(
    input: &ffmpeg::format::context::Input,
    info: &MediaInfo,
    index: usize,
    (sound, quality): (Sound, u32),
    context: &mut ffmpeg::format::context::Output,
    global_header: bool,
) -> Result<AudioSide, ExportError> {
    let stream = input
        .stream(index)
        .ok_or_else(|| failed("the sound's stream is gone"))?;
    let (decoder, time_base) = crate::decode::open_decoder(input, index).map_err(failed)?;
    let decoder = decoder.audio().map_err(failed)?;
    let file_rate = info
        .audio
        .iter()
        .find(|track| track.track.index == index)
        .map_or(decoder.rate(), |track| track.sample_rate);
    let (codec, encoder) = sound_encoder(
        (sound, quality),
        file_rate,
        decoder.channels(),
        global_header,
    )?;
    let mut out = context.add_stream(codec).map_err(failed)?;
    out.set_parameters(&encoder);
    out.set_time_base(ffmpeg::Rational::new(1, encoder.rate() as i32));
    out.set_metadata(stream.metadata().to_owned());
    let output = out.index();
    Ok(AudioSide {
        stream: index,
        decoder,
        time_base,
        encoder,
        output,
        graph: None,
        cursor: None,
    })
}

impl AudioSide {
    /// Takes the sound the decoder has, keeps what is within `span`, and
    /// encodes it at its place in the edited time.
    fn receive(
        &mut self,
        span: &Span,
        start: f64,
        output: &mut Output,
        done: &mut f64,
    ) -> Result<(), ExportError> {
        let mut decoded = ffmpeg::frame::Audio::empty();
        while self.decoder.receive_frame(&mut decoded).is_ok() {
            let rate = f64::from(decoded.rate().max(1));
            let samples = decoded.samples();
            let source = decoded
                .timestamp()
                .or(decoded.pts())
                .and_then(|timestamp| info::seconds(timestamp, self.time_base))
                .map(|seconds| seconds - start)
                .or(self.cursor)
                .unwrap_or(0.0);
            let end = source + samples as f64 / rate;
            self.cursor = Some(end);
            if end <= span.from || source >= span.to {
                continue;
            }
            let skip = if source < span.from {
                (((span.from - source) * rate).round() as usize).min(samples)
            } else {
                0
            };
            let until = if end > span.to {
                (((span.to - source) * rate).round() as usize).min(samples)
            } else {
                samples
            };
            if until <= skip {
                continue;
            }
            let mut frame = if skip > 0 || until < samples {
                ffi::audio_slice(&decoded, skip, until - skip)
                    .ok_or_else(|| failed("cutting sound"))?
            } else {
                decoded.clone()
            };
            let edited = source + skip as f64 / rate + span.shift;
            frame.set_pts(Some((edited * rate).round() as i64));
            if self.graph.is_none() {
                self.graph = Some(self.build(&frame)?);
            }
            if let Some(graph) = &mut self.graph
                && let Some(mut source) = graph.get("in")
            {
                source.source().add(&frame).map_err(failed)?;
            }
            self.pull(output)?;
            *done = done.max(edited);
        }
        Ok(())
    }

    /// The graph that turns sound like `frame` into the encoder's.
    fn build(&self, frame: &ffmpeg::frame::Audio) -> Result<ffmpeg::filter::Graph, ExportError> {
        sound_graph(
            (frame.rate(), frame.format(), &ffi::frame_layout(frame)),
            &self.encoder,
            false,
        )
    }

    fn pull(&mut self, output: &mut Output) -> Result<(), ExportError> {
        let Some(graph) = &mut self.graph else {
            return Ok(());
        };
        let mut filtered = ffmpeg::frame::Audio::empty();
        while let Some(mut sink) = graph.get("out")
            && sink.sink().frame(&mut filtered).is_ok()
        {
            self.encoder.send_frame(&filtered).map_err(failed)?;
            let base = self.encoder.time_base();
            output.drain(&mut self.encoder, self.output, base, 0)?;
        }
        Ok(())
    }

    fn finish(&mut self, output: &mut Output) -> Result<(), ExportError> {
        if let Some(graph) = &mut self.graph
            && let Some(mut source) = graph.get("in")
        {
            let _ = source.source().flush();
        }
        self.pull(output)?;
        let _ = self.encoder.send_eof();
        let base = self.encoder.time_base();
        output.drain(&mut self.encoder, self.output, base, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_keep_their_shape_turned_and_made_smaller() {
        let plain = Transform::default();
        let turned = Transform {
            turns: 1,
            mirrored: false,
        };
        assert_eq!(
            output_size((1920, 1080), 16.0 / 9.0, plain, None),
            (1920, 1080)
        );
        assert_eq!(
            output_size((1920, 1080), 16.0 / 9.0, turned, None),
            (1080, 1920)
        );
        // The shorter side is the one asked for, turned or not.
        assert_eq!(
            output_size((3840, 2160), 16.0 / 9.0, plain, Some(720)),
            (1280, 720)
        );
        assert_eq!(
            output_size((3840, 2160), 16.0 / 9.0, turned, Some(720)),
            (720, 1280)
        );
        // Never larger, and anamorphic pictures come out square.
        assert_eq!(
            output_size((640, 360), 16.0 / 9.0, plain, Some(1080)),
            (640, 360)
        );
        assert_eq!(
            output_size((720, 576), 16.0 / 9.0, plain, None),
            (1024, 576)
        );
    }

    #[test]
    fn filters_turn_then_size() {
        let transform = Transform {
            turns: 1,
            mirrored: true,
        };
        assert_eq!(
            picture_filters(transform, (720, 1280), Pixel::NV12),
            "hflip,transpose=clock,scale=720:1280:flags=bicubic,format=nv12,setsar=1"
        );
    }

    #[test]
    fn sound_is_encoded_as_its_encoder_takes_it() {
        use ffmpeg::format::Sample::{F32, I16, I32};
        use ffmpeg::format::sample::Type::{Packed, Planar};
        assert_eq!(
            sample_format(Sound::Flac, 24, &[I16(Packed), I32(Packed)]),
            Some(I32(Packed))
        );
        assert_eq!(
            sample_format(Sound::Alac, 16, &[I16(Planar), I32(Planar)]),
            Some(I16(Planar))
        );
        assert_eq!(
            sample_format(Sound::Opus, 128, &[I16(Packed), F32(Packed)]),
            Some(F32(Packed))
        );
        // Opus takes 48 kHz, not 44.1.
        assert_eq!(sample_rate(44100, &[48000, 24000, 16000]), 48000);
        assert_eq!(sample_rate(44100, &[]), 44100);
        assert_eq!(sample_rate(96000, &[44100, 32000]), 44100);
        for sound in Sound::ALL {
            assert!(sound.qualities().contains(&sound.usual_quality()));
            assert_eq!(Sound::from_key(sound.key()), Some(sound));
            assert_eq!(Format::from_key(sound.key()), Some(Format::Sound(sound)));
        }
        for format in Format::VIDEO {
            assert_eq!(Format::from_key(format.key()), Some(format));
        }
        assert_eq!(Format::from_key("HEVC"), Some(Format::Hevc));
        assert_eq!(Format::from_key("vp9"), None);
    }

    #[test]
    fn files_are_written_by_their_ending() {
        assert_eq!(muxer(Path::new("a.MOV")), "mov");
        assert_eq!(muxer(Path::new("a.m4a")), "ipod");
        assert_eq!(muxer(Path::new("a")), "mp4");
        assert_eq!(
            temporary_name(Path::new("/tmp/clip.mp4"), ""),
            ".clip.part.mp4"
        );
    }

    #[test]
    fn a_file_is_written_beside_its_place_then_moved_there() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("clip.mp4");
        std::fs::write(&destination, "old").unwrap();
        let temporary = temporary_path(&destination);
        assert_eq!(temporary, dir.path().join(".clip.part.mp4"));
        std::fs::write(&temporary, "new").unwrap();
        put_in_place(&temporary, &destination).unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), b"new");
        assert!(!temporary.exists());
    }

    /// As in a sandbox that lets plaa make only the file chosen. Root may
    /// write anywhere, so there the folder does not refuse.
    #[cfg(unix)]
    #[test]
    fn a_folder_that_takes_no_other_file_leaves_it_among_the_temporary_ones() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("clip.mp4");
        std::fs::write(&destination, "old").unwrap();
        let allow = |mode| {
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(mode)).unwrap();
        };
        allow(0o555);
        if std::fs::write(dir.path().join("probe"), "").is_ok() {
            allow(0o755);
            return;
        }
        let temporary = temporary_path(&destination);
        assert_eq!(temporary.parent(), Some(std::env::temp_dir().as_path()));
        std::fs::write(&temporary, "new").unwrap();
        let finished = put_in_place(&temporary, &destination);
        allow(0o755);
        finished.unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), b"new");
        assert!(!temporary.exists());
    }

    #[test]
    fn a_gif_is_pictures_alone_in_a_gif_file() {
        assert_eq!(Format::from_key("GIF"), Some(Format::Gif));
        assert_eq!(Format::Gif.extension(), "gif");
        let job = Job {
            source: PathBuf::from("clip.mp4"),
            edit: None,
            video: Some(0),
            audio: Some(1),
            format: Format::Gif,
            lines: None,
            quality: None,
            hardware: false,
            destination: PathBuf::from("clip.mp4"),
        };
        assert_eq!(container(&job), "gif");
        assert_eq!(
            container(&Job {
                format: Format::H264,
                ..job
            }),
            "mp4"
        );
        assert!(!Format::Gif.has_sound());
        assert!(Format::H264.has_sound());
        // Recording offers the formats of VIDEO, which a GIF is not.
        assert!(!Format::VIDEO.contains(&Format::Gif));
    }

    #[test]
    fn gif_pictures_come_in_the_colors_their_palette_takes() {
        assert_eq!(
            picture_filters(Transform::default(), (480, 270), Pixel::PAL8),
            "scale=480:270:flags=bicubic,setsar=1,format=bgra"
        );
    }

    /// A picture of `size` in one `color`, blue, green, red and alpha.
    fn filled(size: (u32, u32), color: [u8; 4], pts: i64) -> ffmpeg::frame::Video {
        let mut frame = ffmpeg::frame::Video::new(Pixel::BGRA, size.0, size.1);
        let stride = frame.stride(0);
        for row in frame.data_mut(0).chunks_mut(stride) {
            for pixel in row[..size.0 as usize * 4].chunks_mut(4) {
                pixel.copy_from_slice(&color);
            }
        }
        frame.set_pts(Some(pts));
        frame
    }

    #[test]
    fn a_gif_has_one_palette_from_all_its_pictures() {
        crate::init();
        if !gif_parts() {
            eprintln!("no GIF filters here to test with");
            return;
        }
        let base = ffmpeg::Rational::new(1, 100);
        let colors = [[0, 0, 255, 255], [0, 255, 0, 255], [255, 0, 0, 255]];
        let pictures = || {
            colors
                .iter()
                .enumerate()
                .map(|(at, color)| filled((32, 16), *color, at as i64 * 7))
        };
        let mut palette = Palette::new();
        for picture in pictures() {
            assert!(palette.take(&picture, base).unwrap().is_empty());
        }
        assert!(palette.end().unwrap().is_empty());
        assert!(palette.is_made());
        let mut mapped = Vec::new();
        for picture in pictures() {
            mapped.extend(palette.take(&picture, base).unwrap());
        }
        mapped.extend(palette.end().unwrap());
        assert_eq!(mapped.len(), 3);
        let pts: Vec<_> = mapped.iter().map(|frame| frame.pts()).collect();
        assert_eq!(pts, [Some(0), Some(7), Some(14)]);
        let palette_of = |frame: &ffmpeg::frame::Video| ffi::palette(frame).unwrap();
        let first = palette_of(&mapped[0]);
        for frame in &mapped {
            assert_eq!(frame.format(), Pixel::PAL8);
            assert_eq!(palette_of(frame), first);
        }
        let held = |color: [u8; 4]| first.chunks(4).any(|entry| entry == color);
        assert!(colors.into_iter().all(held), "{first:?}");
    }

    /// The gif muxer's ticks of the pictures kept of those at `times`,
    /// encoded in `base`, about `frame_duration` apart.
    fn kept_ticks(times: &[f64], frame_duration: f64, base: ffmpeg::Rational) -> Vec<i64> {
        use ffmpeg::Rescale;
        let mut thinning = Thinning::new(frame_duration, GIF_RATE);
        times
            .iter()
            .filter_map(|at| {
                let pts = (at / f64::from(base)).round() as i64;
                thinning
                    .keep(*at, pts, base)
                    .then(|| pts.rescale(base, GIF_TICK))
            })
            .collect()
    }

    /// The times of `count` pictures `rate` a second, each rounded down to
    /// `step` seconds as a container's time base does.
    fn times(count: u32, rate: f64, step: f64) -> Vec<f64> {
        (0..count)
            .map(|index| (f64::from(index) / rate / step + 1e-9).floor() * step)
            .collect()
    }

    #[test]
    fn faster_pictures_are_thinned_to_the_rate() {
        let micro = ffmpeg::Rational(1, 1_000_000);
        let count = |rate: u32| {
            let duration = 1.0 / f64::from(rate);
            kept_ticks(&times(rate * 2, f64::from(rate), 1e-6), duration, micro).len()
        };
        assert_eq!(count(30), 30);
        assert_eq!(count(60), 30);
        assert_eq!(count(25), 30);
        // As slow as a GIF's rate or slower, every picture stays.
        assert_eq!(count(15), 30);
        assert_eq!(count(10), 20);
    }

    #[test]
    fn thinned_pictures_keep_an_even_pace() {
        // 30 a second in microseconds and milliseconds, and 29.97 a second.
        for (rate, step, base) in [
            (30.0, 1e-6, ffmpeg::Rational(1, 1_000_000)),
            (30.0, 1e-3, ffmpeg::Rational(1, 1000)),
            (30000.0 / 1001.0, 1.0 / 90000.0, ffmpeg::Rational(1, 90000)),
        ] {
            let ticks = kept_ticks(&times(60, rate, step), 1.0 / rate, base);
            assert_eq!(ticks.len(), 30, "{rate} {step}");
            for pair in ticks.windows(2) {
                assert!(
                    (6..=7).contains(&(pair[1] - pair[0])),
                    "{rate} {step}: {ticks:?}"
                );
            }
        }
    }

    #[test]
    fn a_burst_of_pictures_never_shares_a_tick() {
        // A recording averaging 5 a second, with a burst at 144 a second.
        let mut times: Vec<f64> = (0..72).map(|index| f64::from(index) / 144.0).collect();
        times.extend((1..10).map(f64::from));
        let ticks = kept_ticks(&times, 1.0 / 5.0, ffmpeg::Rational(1, 1000));
        for pair in ticks.windows(2) {
            assert!(pair[1] - pair[0] >= 5, "{ticks:?}");
        }
        // The burst's half second gives 8 pictures, then one a second.
        assert_eq!(ticks.len(), 8 + 9, "{ticks:?}");
    }

    #[test]
    fn a_late_picture_is_not_followed_at_once() {
        // The first is late in its slot and the next just past it, in one
        // tick; the next kept is half a slot on.
        let base = ffmpeg::Rational(1, 1_000_000);
        let ticks = kept_ticks(&[0.0662, 0.0665, 0.07, 0.1], 0.001, base);
        assert_eq!(ticks, [7, 10]);
    }
}
