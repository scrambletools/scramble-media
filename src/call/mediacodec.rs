//! Android's own H.264 encoder. FFmpeg's use of it can neither ask for a key picture nor change its rate as it codes, and a call needs both.
#![allow(unsafe_code)]

use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr::{NonNull, null_mut};
use std::time::{Duration, Instant};

use ffmpeg::format::Pixel;
use ffmpeg_next as ffmpeg;

use super::picture::CodedPicture;

#[repr(C)]
#[derive(Default)]
struct BufferInfo {
    offset: i32,
    size: i32,
    time: i64,
    flags: u32,
}

#[link(name = "mediandk")]
unsafe extern "C" {
    fn AMediaCodec_createEncoderByType(mime: *const c_char) -> *mut c_void;
    fn AMediaCodec_delete(codec: *mut c_void) -> c_int;
    fn AMediaCodec_configure(
        codec: *mut c_void,
        format: *const c_void,
        surface: *mut c_void,
        crypto: *mut c_void,
        flags: u32,
    ) -> c_int;
    fn AMediaCodec_start(codec: *mut c_void) -> c_int;
    fn AMediaCodec_stop(codec: *mut c_void) -> c_int;
    fn AMediaCodec_getInputFormat(codec: *mut c_void) -> *mut c_void;
    fn AMediaCodec_setParameters(codec: *mut c_void, parameters: *const c_void) -> c_int;
    fn AMediaCodec_dequeueInputBuffer(codec: *mut c_void, wait: i64) -> isize;
    fn AMediaCodec_getInputBuffer(codec: *mut c_void, index: usize, size: *mut usize) -> *mut u8;
    fn AMediaCodec_queueInputBuffer(
        codec: *mut c_void,
        index: usize,
        offset: isize,
        size: usize,
        time: u64,
        flags: u32,
    ) -> c_int;
    fn AMediaCodec_dequeueOutputBuffer(
        codec: *mut c_void,
        info: *mut BufferInfo,
        wait: i64,
    ) -> isize;
    fn AMediaCodec_getOutputBuffer(codec: *mut c_void, index: usize, size: *mut usize) -> *mut u8;
    fn AMediaCodec_releaseOutputBuffer(codec: *mut c_void, index: usize, render: bool) -> c_int;
    fn AMediaFormat_new() -> *mut c_void;
    fn AMediaFormat_delete(format: *mut c_void) -> c_int;
    fn AMediaFormat_setInt32(format: *mut c_void, name: *const c_char, value: i32);
    fn AMediaFormat_setString(format: *mut c_void, name: *const c_char, value: *const c_char);
    fn AMediaFormat_getInt32(format: *mut c_void, name: *const c_char, value: *mut i32) -> bool;
}

const H264: &CStr = c"video/avc";
const CONFIGURE_ENCODE: u32 = 1;
const FLAG_KEY: u32 = 1;
const FLAG_CONFIG: u32 = 2;
const FLAG_END: u32 = 4;
const TRY_AGAIN: isize = -1;
const FORMAT_CHANGED: isize = -2;
const BUFFERS_CHANGED: isize = -3;
/// `COLOR_FormatYUV420SemiPlanar` and `COLOR_FormatYUV420Planar`.
const LAYOUTS: [(i32, Pixel); 2] = [(21, Pixel::NV12), (19, Pixel::YUV420P)];

const ROOM_WAIT: Duration = Duration::from_millis(100);
/// Most phones code a picture sooner than this, so it goes out at once rather than with the next.
const CODED_WAIT: Duration = Duration::from_millis(20);
const END_WAIT: Duration = Duration::from_millis(500);

/// Android's name for a `level_idc`.
fn level_named(level: u8) -> i32 {
    match level {
        ..=31 => 0x200,
        32 => 0x400,
        40 => 0x800,
        41 => 0x1000,
        42 => 0x2000,
        50 => 0x4000,
        51 => 0x8000,
        _ => 0x10000,
    }
}

struct Format(NonNull<c_void>);

impl Format {
    fn new(values: &[(&CStr, i32)]) -> Option<Self> {
        // SAFETY: a new format, which copies each name and value given.
        unsafe {
            let format = NonNull::new(AMediaFormat_new())?;
            for (name, value) in values {
                AMediaFormat_setInt32(format.as_ptr(), name.as_ptr(), *value);
            }
            Some(Self(format))
        }
    }

    fn get(&self, name: &CStr) -> Option<usize> {
        let mut value = 0;
        // SAFETY: the format lives as long as this.
        let found = unsafe { AMediaFormat_getInt32(self.0.as_ptr(), name.as_ptr(), &mut value) };
        found
            .then_some(value)
            .and_then(|value| usize::try_from(value).ok())
            .filter(|value| *value > 0)
    }
}

impl Drop for Format {
    fn drop(&mut self) {
        // SAFETY: it's this one's own.
        unsafe { AMediaFormat_delete(self.0.as_ptr()) };
    }
}

struct Codec(NonNull<c_void>);

impl Drop for Codec {
    fn drop(&mut self) {
        // SAFETY: it's this one's own, and stopping one not started only fails.
        unsafe {
            AMediaCodec_stop(self.0.as_ptr());
            AMediaCodec_delete(self.0.as_ptr());
        }
    }
}

pub(super) struct Encoder {
    codec: Codec,
    size: (usize, usize),
    pixel: Pixel,
    /// The bytes from one row to the next, and the rows from one plane to the next.
    stride: usize,
    rows: usize,
    /// The parameter sets, which Android gives once, before the first picture.
    sets: Vec<u8>,
    waiting: usize,
}

// SAFETY: the codec may be used from any thread, one at a time.
unsafe impl Send for Encoder {}

fn micros(wait: Duration) -> i64 {
    i64::try_from(wait.as_micros()).unwrap_or(i64::MAX)
}

fn whole(value: u64) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

impl Encoder {
    /// Opens the phone's best encoder. Some take neither a steady rate nor a profile, so it asks again without.
    pub fn open(size: (u32, u32), rate: u32, bits: u64, key_every: Duration) -> Option<Self> {
        [true, false].into_iter().find_map(|strict| {
            LAYOUTS.into_iter().find_map(|(layout, pixel)| {
                Self::open_as(size, rate, bits, key_every, (layout, pixel), strict)
            })
        })
    }

    fn open_as(
        size: (u32, u32),
        rate: u32,
        bits: u64,
        key_every: Duration,
        (layout, pixel): (i32, Pixel),
        strict: bool,
    ) -> Option<Self> {
        let mut values = vec![
            (c"width", whole(size.0.into())),
            (c"height", whole(size.1.into())),
            (c"color-format", layout),
            (c"bitrate", whole(bits)),
            (c"frame-rate", whole(rate.into())),
            (c"i-frame-interval", whole(key_every.as_secs())),
            (c"color-standard", 1),
            (c"color-range", 2),
            (c"color-transfer", 3),
            (c"max-bframes", 0),
            (c"priority", 0),
            (c"latency", 1),
        ];
        if strict {
            // Constant bits, and the constrained baseline profile at the lowest level for the size, 3.1 at least.
            let level = crate::h264::level_for(size.0, size.1, rate.min(30));
            values.extend([
                (c"bitrate-mode", 2),
                (c"profile", 0x10000),
                (c"level", level_named(level.max(31))),
            ]);
        }
        let format = Format::new(&values)?;
        // SAFETY: the codec and format live through these calls, and each result is checked.
        unsafe {
            AMediaFormat_setString(format.0.as_ptr(), c"mime".as_ptr(), H264.as_ptr());
            let codec = Codec(NonNull::new(AMediaCodec_createEncoderByType(
                H264.as_ptr(),
            ))?);
            let at = codec.0.as_ptr();
            if AMediaCodec_configure(
                at,
                format.0.as_ptr(),
                null_mut(),
                null_mut(),
                CONFIGURE_ENCODE,
            ) != 0
                || AMediaCodec_start(at) != 0
            {
                return None;
            }
            let taken = NonNull::new(AMediaCodec_getInputFormat(at)).map(Format);
            let taken = |name| taken.as_ref().and_then(|taken| taken.get(name));
            let size = (size.0 as usize, size.1 as usize);
            Some(Self {
                stride: taken(c"stride").unwrap_or(0).max(size.0),
                rows: taken(c"slice-height").unwrap_or(0).max(size.1),
                codec,
                size,
                pixel,
                sets: Vec::new(),
                waiting: 0,
            })
        }
    }

    pub fn pixel(&self) -> Pixel {
        self.pixel
    }

    pub fn set_bits(&mut self, bits: u64) {
        self.tell(c"video-bitrate", whole(bits));
    }

    fn tell(&self, name: &CStr, value: i32) {
        if let Some(parameters) = Format::new(&[(name, value)]) {
            // SAFETY: both live through the call, which copies the parameters.
            unsafe { AMediaCodec_setParameters(self.codec.0.as_ptr(), parameters.0.as_ptr()) };
        }
    }

    /// Codes `frame`, in this encoder's size and pixel format: false when it had no room for it.
    pub fn code(
        &mut self,
        frame: &ffmpeg::frame::Video,
        time: Duration,
        key: bool,
        coded: &mut Vec<CodedPicture>,
    ) -> Result<bool, String> {
        // SAFETY: the codec is started.
        let index =
            unsafe { AMediaCodec_dequeueInputBuffer(self.codec.0.as_ptr(), micros(ROOM_WAIT)) };
        if index == TRY_AGAIN {
            self.take(Duration::ZERO, coded)?;
            return Ok(false);
        }
        let index = usize::try_from(index).map_err(|_| format!("no room for it: {index}"))?;
        if key {
            self.tell(c"request-sync", 0);
        }
        let mut room = 0;
        // SAFETY: the buffer is this side's, `room` bytes long, until it is queued.
        let filled = unsafe {
            let to = AMediaCodec_getInputBuffer(self.codec.0.as_ptr(), index, &mut room);
            if to.is_null() {
                return Err("it gave no room for a picture".into());
            }
            self.fill(frame, std::slice::from_raw_parts_mut(to, room))
        };
        // SAFETY: the index is the one given above, and no more is queued than was filled.
        let queued = unsafe {
            AMediaCodec_queueInputBuffer(
                self.codec.0.as_ptr(),
                index,
                0,
                filled,
                u64::try_from(time.as_micros()).unwrap_or(u64::MAX),
                0,
            )
        };
        if queued != 0 {
            return Err(format!("it did not take a picture: {queued}"));
        }
        if filled == 0 {
            return Err(format!(
                "its room of {room} bytes is too small for a picture"
            ));
        }
        self.waiting += 1;
        self.take(CODED_WAIT, coded)?;
        Ok(true)
    }

    fn fill(&self, frame: &ffmpeg::frame::Video, to: &mut [u8]) -> usize {
        copy(frame, (self.stride, self.rows), self.size, to)
            .or_else(|| copy(frame, self.size, self.size, to))
            .unwrap_or(0)
    }

    /// Takes what is coded, waiting for a picture up to `wait`.
    fn take(&mut self, wait: Duration, coded: &mut Vec<CodedPicture>) -> Result<bool, String> {
        let until = Instant::now() + wait;
        loop {
            let left = if self.waiting == 0 {
                Duration::ZERO
            } else {
                until.saturating_duration_since(Instant::now())
            };
            let mut info = BufferInfo::default();
            let codec = self.codec.0.as_ptr();
            // SAFETY: the codec is started, and `info` is written before it returns.
            let index = unsafe { AMediaCodec_dequeueOutputBuffer(codec, &mut info, micros(left)) };
            match index {
                TRY_AGAIN => return Ok(false),
                FORMAT_CHANGED | BUFFERS_CHANGED => continue,
                _ => {}
            }
            let index = usize::try_from(index).map_err(|_| format!("it stopped: {index}"))?;
            let mut size = 0;
            // SAFETY: the buffer is this side's, `size` bytes long, until it is released, and is copied before.
            let data = unsafe {
                let from = AMediaCodec_getOutputBuffer(codec, index, &mut size);
                let range = usize::try_from(info.offset)
                    .ok()
                    .zip(usize::try_from(info.size).ok())
                    .map(|(offset, length)| offset..offset.saturating_add(length));
                let data = (!from.is_null())
                    .then(|| std::slice::from_raw_parts(from, size))
                    .zip(range)
                    .and_then(|(all, range)| all.get(range))
                    .map(<[u8]>::to_vec)
                    .unwrap_or_default();
                AMediaCodec_releaseOutputBuffer(codec, index, false);
                data
            };
            if info.flags & FLAG_CONFIG != 0 {
                self.sets = data;
                continue;
            }
            if !data.is_empty() {
                self.waiting = self.waiting.saturating_sub(1);
                let key = info.flags & FLAG_KEY != 0;
                coded.push(CodedPicture {
                    time: Duration::from_micros(u64::try_from(info.time).unwrap_or(0)),
                    data: if key { self.whole_key(data) } else { data },
                    key,
                });
            }
            if info.flags & FLAG_END != 0 {
                return Ok(true);
            }
        }
    }

    fn whole_key(&self, picture: Vec<u8>) -> Vec<u8> {
        let has_sets = picture
            .windows(4)
            .take(64)
            .any(|unit| unit[..3] == [0, 0, 1] && unit[3] & 0x1f == 7);
        if has_sets {
            return picture;
        }
        [self.sets.as_slice(), &picture].concat()
    }

    pub fn finish(&mut self, coded: &mut Vec<CodedPicture>) {
        // SAFETY: the codec is started, and an empty buffer is queued only where one was given.
        let ended = unsafe {
            let codec = self.codec.0.as_ptr();
            usize::try_from(AMediaCodec_dequeueInputBuffer(codec, micros(ROOM_WAIT))).is_ok_and(
                |index| AMediaCodec_queueInputBuffer(codec, index, 0, 0, 0, FLAG_END) == 0,
            )
        };
        if ended {
            self.waiting += 1;
            let _ = self.take(END_WAIT, coded);
        }
    }
}

/// Copies `frame`'s planes `to` a buffer with `stride` bytes a row and `rows` rows a plane, giving how long they are, or nothing where they don't fit.
fn copy(
    frame: &ffmpeg::frame::Video,
    (stride, rows): (usize, usize),
    (width, height): (usize, usize),
    to: &mut [u8],
) -> Option<usize> {
    let (half_stride, half_rows) = (stride / 2, rows / 2);
    let luma = stride * rows;
    let planes: &[(usize, usize, usize, usize)] = if frame.format() == Pixel::NV12 {
        &[
            (0, stride, width, height),
            (luma, stride, width, height / 2),
        ]
    } else {
        &[
            (0, stride, width, height),
            (luma, half_stride, width / 2, height / 2),
            (
                luma + half_stride * half_rows,
                half_stride,
                width / 2,
                height / 2,
            ),
        ]
    };
    let (start, across, row, down) = *planes.last()?;
    let end = start + across * down.checked_sub(1)? + row;
    if end > to.len() {
        return None;
    }
    for (plane, (start, across, row, down)) in planes.iter().enumerate() {
        let (data, from) = (frame.data(plane), frame.stride(plane));
        for line in 0..*down {
            to[start + line * across..][..*row].copy_from_slice(&data[line * from..][..*row]);
        }
    }
    Some(end)
}
