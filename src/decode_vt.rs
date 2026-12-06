//! Decoding on a Mac with VideoToolbox itself, several pictures in flight
//! at once. FFmpeg's VideoToolbox decoder sends a picture and waits for
//! it, which holds 8K60 HEVC below real time on an M4 Mac mini; here a
//! VTDecompressionSession decodes asynchronously and hands the pictures
//! back in presentation order. It takes H.264 and HEVC as MP4, MOV and
//! Matroska carry them, with lengths before each NAL unit and the
//! parameters in the stream's avcC or hvcC, at 4:2:0 in 8 or 10 bits;
//! anything else, and a session macOS will not open on the graphics card,
//! stays with FFmpeg. Each picture comes back as an FFmpeg frame of
//! macOS's NV12, or P010 for 10 bits, which the shader reads as it is:
//! the frame's planes are the decoder's own IOSurface-backed buffer,
//! locked for reading, not a copy, and the frame names that buffer, so the
//! interface can hand it to Metal as it is (`surface_of`).

#![allow(unsafe_code)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use ffmpeg::format::Pixel;
use ffmpeg_next as ffmpeg;
use ffmpeg_next::ffi as av;
use objc2::runtime::AnyObject;
use objc2_core_foundation::{CFData, CFDictionary, CFRetained, CFString};
use objc2_core_media::{
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMSampleTimingInfo, CMTime,
    CMVideoFormatDescriptionCreate, kCMBlockBufferAssureMemoryNowFlag,
    kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms, kCMTimeInvalid,
    kCMVideoCodecType_H264, kCMVideoCodecType_HEVC,
};
use objc2_core_video::{
    CVImageBuffer, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
    CVPixelBufferGetHeight, CVPixelBufferGetHeightOfPlane, CVPixelBufferGetWidth,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferMetalCompatibilityKey,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
    kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange,
};
use objc2_foundation::{NSDictionary, NSNumber, NSString};
use objc2_video_toolbox::{
    VTDecodeFrameFlags, VTDecodeInfoFlags, VTDecompressionOutputCallbackRecord,
    VTDecompressionSession, kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder,
};

/// The most packets decoding at once: beyond it, sending waits a moment
/// for pictures to land, so memory stays bounded. More than H.264's and
/// HEVC's 16 reference pictures, which the decoder may hold to reorder.
const MOST_IN_FLIGHT: usize = 24;
/// How long sending waits for room, at most, before it sends anyway.
const ROOM_WAIT: Duration = Duration::from_millis(50);

/// What the session's callback hands its pictures to, and what it needs to
/// make them FFmpeg's frames.
struct Out {
    ready: Mutex<VecDeque<ffmpeg::frame::Video>>,
    /// Packets sent and not yet answered, and their landing.
    flight: Mutex<usize>,
    landed: Condvar,
    /// The frames' format: NV12, or P010 for 10 bits.
    pixel: Pixel,
    /// The stream's time base, as presentation times come back in it.
    time_base: (i64, i32),
    /// What the stream says of its colors and pixel shape, which FFmpeg's
    /// decoder would put on each frame.
    color: Color,
}

#[derive(Clone, Copy)]
struct Color {
    range: av::AVColorRange,
    space: av::AVColorSpace,
    primaries: av::AVColorPrimaries,
    transfer: av::AVColorTransferCharacteristic,
    chroma: av::AVChromaLocation,
    aspect: av::AVRational,
}

impl Out {
    fn flight(&self) -> MutexGuard<'_, usize> {
        self.flight.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn ready(&self) -> MutexGuard<'_, VecDeque<ffmpeg::frame::Video>> {
        self.ready.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A stream's pictures, decoded by VideoToolbox as they are sent. Dropping
/// it waits for those in flight, then ends the session.
pub(crate) struct VtDecoder {
    session: CFRetained<VTDecompressionSession>,
    format: CFRetained<CMFormatDescription>,
    /// What the session's callback was given, released once it is gone.
    out: *const Out,
    size: (u32, u32),
}

// SAFETY: a decompression session and format description may be used from
// any thread; `out` is shared with the callback only through its mutexes.
unsafe impl Send for VtDecoder {}

impl VtDecoder {
    /// A session for the stream `parameters` describe, its packets' times
    /// in `time_base`, or none where VideoToolbox should not take it.
    pub(crate) fn open(
        parameters: &ffmpeg::codec::Parameters,
        time_base: ffmpeg::Rational,
    ) -> Option<Self> {
        let (codec, atom) = match parameters.id() {
            ffmpeg::codec::Id::H264 => (kCMVideoCodecType_H264, "avcC"),
            ffmpeg::codec::Id::HEVC => (kCMVideoCodecType_HEVC, "hvcC"),
            _ => return None,
        };
        // SAFETY: the parameters are the stream's, valid while it is
        // open; their extradata is `extradata_size` bytes long.
        let (raw, extradata) = unsafe {
            let raw = &*parameters.as_ptr();
            let extradata = match (raw.extradata.is_null(), usize::try_from(raw.extradata_size)) {
                (false, Ok(size)) if size > 0 => std::slice::from_raw_parts(raw.extradata, size),
                _ => return None,
            };
            (raw, extradata)
        };
        // avcC and hvcC begin with their version, 1; Annex B, as in MPEG
        // TS, begins with a start code, and stays with FFmpeg.
        if extradata.first() != Some(&1) {
            return None;
        }
        let format = raw.format;
        let pixel = if format == av::AVPixelFormat::AV_PIX_FMT_YUV420P as i32
            || format == av::AVPixelFormat::AV_PIX_FMT_YUVJ420P as i32
            // Unknown until FFmpeg parses the stream: 8 bits unless it
            // says otherwise.
            || format < 0
        {
            Pixel::NV12
        } else if format == av::AVPixelFormat::AV_PIX_FMT_YUV420P10LE as i32 {
            Pixel::P010LE
        } else {
            return None;
        };
        let size = (
            u32::try_from(raw.width).ok().filter(|width| *width > 0)?,
            u32::try_from(raw.height)
                .ok()
                .filter(|height| *height > 0)?,
        );
        let color = Color {
            range: raw.color_range,
            space: raw.color_space,
            primaries: raw.color_primaries,
            transfer: raw.color_trc,
            chroma: raw.chroma_location,
            aspect: raw.sample_aspect_ratio,
        };
        let out = std::sync::Arc::new(Out {
            ready: Mutex::new(VecDeque::new()),
            flight: Mutex::new(0),
            landed: Condvar::new(),
            pixel,
            time_base: (i64::from(time_base.numerator()), time_base.denominator()),
            color,
        });
        // SAFETY: Core Media's and VideoToolbox's objects made as they
        // document, from dictionaries of Foundation's objects, toll-free
        // bridged to Core Foundation's; the callback's reference is `out`,
        // kept until the session is invalidated.
        unsafe {
            let format = format_description(codec, size, atom, extradata)?;
            let attributes = destination(pixel);
            let attributes: &CFDictionary =
                &*(&*attributes as *const NSDictionary<NSString, AnyObject>).cast();
            let hardware = key(kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder);
            let yes: &AnyObject = &NSNumber::numberWithBool(true);
            let specification =
                NSDictionary::<NSString, AnyObject>::from_slices(&[hardware], &[yes]);
            let specification: &CFDictionary =
                &*(&*specification as *const NSDictionary<NSString, AnyObject>).cast();
            let refcon = std::sync::Arc::into_raw(out);
            let record = VTDecompressionOutputCallbackRecord {
                decompressionOutputCallback: Some(decoded),
                decompressionOutputRefCon: refcon.cast_mut().cast(),
            };
            let mut session: *mut VTDecompressionSession = ptr::null_mut();
            let status = VTDecompressionSession::create(
                None,
                &format,
                Some(specification),
                Some(attributes),
                &record,
                NonNull::from(&mut session),
            );
            let Some(session) = NonNull::new(session).filter(|_| status == 0) else {
                drop(std::sync::Arc::from_raw(refcon));
                return None;
            };
            Some(Self {
                session: CFRetained::from_raw(session),
                format,
                out: refcon,
                size,
            })
        }
    }

    pub(crate) fn width(&self) -> u32 {
        self.size.0
    }

    pub(crate) fn height(&self) -> u32 {
        self.size.1
    }

    fn out(&self) -> &Out {
        // SAFETY: `out` lives as long as the decoder.
        unsafe { &*self.out }
    }

    /// Sends `packet` to decode. It goes at once while fewer than
    /// `MOST_IN_FLIGHT` are decoding, else after a moment's wait.
    pub(crate) fn send_packet(&mut self, packet: &ffmpeg::Packet) -> Result<(), ffmpeg::Error> {
        let data = packet
            .data()
            .filter(|data| !data.is_empty())
            .ok_or(ffmpeg::Error::InvalidData)?;
        let out = self.out();
        {
            let mut flight = out.flight();
            if *flight >= MOST_IN_FLIGHT {
                flight = out
                    .landed
                    .wait_timeout(flight, ROOM_WAIT)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
            *flight += 1;
        }
        // SAFETY: a block buffer of the packet's size, filled from it, in
        // a sample buffer of the stream's format with the packet's times;
        // the session takes its own reference to what it keeps.
        let status = unsafe {
            let mut block: *mut CMBlockBuffer = ptr::null_mut();
            let status = CMBlockBuffer::create_with_memory_block(
                None,
                ptr::null_mut(),
                data.len(),
                None,
                ptr::null(),
                0,
                data.len(),
                kCMBlockBufferAssureMemoryNowFlag,
                NonNull::from(&mut block),
            );
            match NonNull::new(block).filter(|_| status == 0) {
                None => status.min(-1),
                Some(block) => {
                    let block = CFRetained::from_raw(block);
                    let source = NonNull::new(data.as_ptr().cast_mut()).map(NonNull::cast);
                    let copied = source.map_or(-1, |source| {
                        CMBlockBuffer::replace_data_bytes(source, &block, 0, data.len())
                    });
                    if copied == 0 {
                        self.decode(packet, &block, data.len())
                    } else {
                        copied
                    }
                }
            }
        };
        if status == 0 {
            Ok(())
        } else {
            let mut flight = out.flight();
            *flight = flight.saturating_sub(1);
            Err(ffmpeg::Error::InvalidData)
        }
    }

    /// Decodes the packet in `block`, of `size` bytes.
    ///
    /// # Safety
    /// `block` holds the packet's data.
    unsafe fn decode(&self, packet: &ffmpeg::Packet, block: &CMBlockBuffer, size: usize) -> i32 {
        let timing = CMSampleTimingInfo {
            duration: self.time(Some(packet.duration()).filter(|duration| *duration > 0)),
            presentationTimeStamp: self.time(packet.pts()),
            decodeTimeStamp: self.time(packet.dts()),
        };
        // SAFETY: one sample of one timing and one size, in the stream's
        // format; the session decodes it asynchronously, its pictures in
        // presentation order.
        unsafe {
            let mut sample: *mut CMSampleBuffer = ptr::null_mut();
            let status = CMSampleBuffer::create_ready(
                None,
                Some(block),
                Some(&*self.format),
                1,
                1,
                &timing,
                1,
                &size,
                NonNull::from(&mut sample),
            );
            let Some(sample) = NonNull::new(sample).filter(|_| status == 0) else {
                return status.min(-1);
            };
            let sample = CFRetained::from_raw(sample);
            let mut info = VTDecodeInfoFlags::empty();
            self.session.decode_frame(
                &sample,
                VTDecodeFrameFlags::Frame_EnableAsynchronousDecompression
                    | VTDecodeFrameFlags::Frame_EnableTemporalProcessing,
                ptr::null_mut(),
                &mut info,
            )
        }
    }

    /// `timestamp`, in the stream's time base, as Core Media's time.
    fn time(&self, timestamp: Option<i64>) -> CMTime {
        let (numerator, denominator) = self.out().time_base;
        match timestamp {
            Some(timestamp) if denominator > 0 => {
                // SAFETY: a time of a value and a positive timescale.
                unsafe { CMTime::new(timestamp.saturating_mul(numerator), denominator) }
            }
            // SAFETY: Core Media's constant.
            _ => unsafe { kCMTimeInvalid },
        }
    }

    /// The next picture decoded, in presentation order, or EAGAIN while
    /// none is ready.
    pub(crate) fn receive_frame(
        &mut self,
        frame: &mut ffmpeg::frame::Video,
    ) -> Result<(), ffmpeg::Error> {
        match self.out().ready().pop_front() {
            Some(picture) => {
                *frame = picture;
                Ok(())
            }
            None => Err(ffmpeg::Error::Other {
                errno: ffmpeg::util::error::EAGAIN,
            }),
        }
    }

    /// The pictures the session holds, as the stream ends.
    pub(crate) fn send_eof(&mut self) -> Result<(), ffmpeg::Error> {
        // SAFETY: the session's own calls; they return once its pictures
        // have come out.
        unsafe {
            self.session.finish_delayed_frames();
            self.session.wait_for_asynchronous_frames();
        }
        Ok(())
    }

    /// Lets go of every picture decoding or decoded, as after a seek.
    pub(crate) fn flush(&mut self) {
        let _ = self.send_eof();
        self.out().ready().clear();
    }
}

impl Drop for VtDecoder {
    fn drop(&mut self) {
        // SAFETY: once its pictures are out and it is invalidated, the
        // session calls back no more, and its reference is released.
        unsafe {
            self.session.wait_for_asynchronous_frames();
            self.session.invalidate();
            drop(std::sync::Arc::from_raw(self.out));
        }
    }
}

/// A Core Foundation string constant as Foundation's, toll-free bridged.
///
/// # Safety
/// `string` is a valid CFString.
unsafe fn key(string: &CFString) -> &NSString {
    // SAFETY: CFString and NSString are toll-free bridged.
    unsafe { &*(string as *const CFString).cast() }
}

/// The video format description of `codec` pictures `size` big, with the
/// stream's `atom` (avcC or hvcC) as its sample description says.
///
/// # Safety
/// `extradata` is the stream's avcC or hvcC.
unsafe fn format_description(
    codec: u32,
    size: (u32, u32),
    atom: &str,
    extradata: &[u8],
) -> Option<CFRetained<CMFormatDescription>> {
    // SAFETY: dictionaries of Foundation's objects, toll-free bridged to
    // the CFDictionary Core Media takes, which it deep-copies.
    unsafe {
        let data = CFData::from_bytes(extradata);
        let data: &AnyObject = &*(&*data as *const CFData).cast();
        let atoms = NSDictionary::<NSString, AnyObject>::from_slices(
            &[&*NSString::from_str(atom)],
            &[data],
        );
        let atoms: &AnyObject = &atoms;
        let extensions = NSDictionary::<NSString, AnyObject>::from_slices(
            &[key(
                kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms,
            )],
            &[atoms],
        );
        let extensions: &CFDictionary =
            &*(&*extensions as *const NSDictionary<NSString, AnyObject>).cast();
        let mut format: *const CMFormatDescription = ptr::null();
        let status = CMVideoFormatDescriptionCreate(
            None,
            codec,
            i32::try_from(size.0).ok()?,
            i32::try_from(size.1).ok()?,
            Some(extensions),
            NonNull::from(&mut format),
        );
        NonNull::new(format.cast_mut())
            .filter(|_| status == 0)
            .map(|format| CFRetained::from_raw(format))
    }
}

/// The pixel buffers the session decodes into: `pixel`'s format, backed by
/// IOSurfaces Metal can read, as the next step will.
///
/// # Safety
/// Core Video's keys are valid strings.
unsafe fn destination(pixel: Pixel) -> objc2::rc::Retained<NSDictionary<NSString, AnyObject>> {
    let format = if pixel == Pixel::P010LE {
        kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange
    } else {
        kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
    };
    // SAFETY: Core Video's key constants.
    unsafe {
        let format: &AnyObject = &NSNumber::numberWithUnsignedInt(format);
        let surface: &AnyObject = &NSDictionary::<NSString, AnyObject>::new();
        let metal: &AnyObject = &NSNumber::numberWithBool(true);
        NSDictionary::<NSString, AnyObject>::from_slices(
            &[
                key(kCVPixelBufferPixelFormatTypeKey),
                key(kCVPixelBufferIOSurfacePropertiesKey),
                key(kCVPixelBufferMetalCompatibilityKey),
            ],
            &[format, surface, metal],
        )
    }
}

/// VideoToolbox's callback with a decoded picture, or a packet it could
/// not decode: the picture is copied into an FFmpeg frame and queued in
/// presentation order, and the packet counted as landed.
unsafe extern "C-unwind" fn decoded(
    refcon: *mut c_void,
    _frame: *mut c_void,
    status: i32,
    flags: VTDecodeInfoFlags,
    image: *mut CVImageBuffer,
    time: CMTime,
    _duration: CMTime,
) {
    // SAFETY: the reference is the `Out` the session was made with, valid
    // until it is invalidated; the image, when given, is the callback's.
    let out = unsafe { &*refcon.cast::<Out>() };
    if status == 0 && !image.is_null() && !flags.contains(VTDecodeInfoFlags::FrameDropped) {
        // SAFETY: as above.
        let image = unsafe { &*image };
        if let Some(mut frame) = wrap(image, out.pixel).or_else(|| copy(image, out.pixel)) {
            let (numerator, _) = out.time_base;
            let pts = (time.timescale > 0).then(|| time.value / numerator.max(1));
            frame.set_pts(pts);
            // SAFETY: plain fields of the frame FFmpeg made.
            unsafe {
                let raw = &mut *frame.as_mut_ptr();
                raw.color_range = out.color.range;
                raw.colorspace = out.color.space;
                raw.color_primaries = out.color.primaries;
                raw.color_trc = out.color.transfer;
                raw.chroma_location = out.color.chroma;
                raw.sample_aspect_ratio = out.color.aspect;
                raw.best_effort_timestamp = pts.unwrap_or(av::AV_NOPTS_VALUE);
            }
            let mut ready = out.ready();
            let at = ready
                .iter()
                .rposition(|queued| queued.pts() <= pts)
                .map_or(0, |index| index + 1);
            ready.insert(at, frame);
        }
    }
    let mut flight = out.flight();
    *flight = flight.saturating_sub(1);
    out.landed.notify_all();
}

/// What keeps a decoded picture's pixel buffer alive, and locked for
/// reading, while an FFmpeg frame shows its planes.
struct Held(CFRetained<CVImageBuffer>);

/// Frees the frame's buffer: unlocks the pixel buffer and lets it go.
unsafe extern "C" fn release(opaque: *mut c_void, _data: *mut u8) {
    // SAFETY: `opaque` is the `Held` boxed for this buffer, freed once, as
    // FFmpeg frees the buffer.
    let held = unsafe { Box::from_raw(opaque.cast::<Held>()) };
    // SAFETY: `wrap` locked it for reading.
    unsafe { CVPixelBufferUnlockBaseAddress(&held.0, CVPixelBufferLockFlags::ReadOnly) };
}

/// Frees the frame's note of its pixel buffer: lets that reference go.
unsafe extern "C" fn forget(opaque: *mut c_void, _data: *mut u8) {
    // SAFETY: `opaque` is the reference `wrap` took for the note.
    drop(unsafe { CFRetained::from_raw(NonNull::new_unchecked(opaque.cast::<CVImageBuffer>())) });
}

/// `image`, macOS's NV12 or P010, as an FFmpeg frame of `pixel` whose
/// planes are its own memory, not a copy: the frame holds it locked for
/// reading until FFmpeg frees the frame, and notes it in `opaque_ref`, for
/// `surface_of`.
pub(crate) fn wrap(image: &CVImageBuffer, pixel: Pixel) -> Option<ffmpeg::frame::Video> {
    let (width, height) = (CVPixelBufferGetWidth(image), CVPixelBufferGetHeight(image));
    let (width, height) = (i32::try_from(width).ok()?, i32::try_from(height).ok()?);
    // SAFETY: the buffer is locked for reading before its planes' addresses
    // are taken, and stays locked, and retained, as long as the frame's
    // buffer, whose free unlocks it; the note holds a reference of its own.
    unsafe {
        if CVPixelBufferLockBaseAddress(image, CVPixelBufferLockFlags::ReadOnly) != 0 {
            return None;
        }
        let unlock = || {
            CVPixelBufferUnlockBaseAddress(image, CVPixelBufferLockFlags::ReadOnly);
        };
        let mut frame = ffmpeg::frame::Video::empty();
        let raw = &mut *frame.as_mut_ptr();
        raw.format = av::AVPixelFormat::from(pixel) as i32;
        raw.width = width;
        raw.height = height;
        let mut end = 0usize;
        for plane in 0..2 {
            let base = CVPixelBufferGetBaseAddressOfPlane(image, plane).cast::<u8>();
            let stride = CVPixelBufferGetBytesPerRowOfPlane(image, plane);
            let rows = CVPixelBufferGetHeightOfPlane(image, plane);
            let Ok(linesize) = i32::try_from(stride) else {
                unlock();
                return None;
            };
            if base.is_null() {
                unlock();
                return None;
            }
            raw.data[plane] = base;
            raw.linesize[plane] = linesize;
            end = end.max(base as usize + stride * rows);
        }
        // The buffer spans both planes, as FFmpeg finds a plane's buffer by
        // its address.
        let start = raw.data[0].min(raw.data[1]);
        let size = end.saturating_sub(start as usize);
        let held = Box::into_raw(Box::new(Held(CFRetained::retain(NonNull::from(image)))));
        let buffer = av::av_buffer_create(
            start,
            size,
            Some(release),
            held.cast(),
            av::AV_BUFFER_FLAG_READONLY,
        );
        if buffer.is_null() {
            drop(Box::from_raw(held));
            unlock();
            return None;
        }
        raw.buf[0] = buffer;
        let noted = CFRetained::into_raw(CFRetained::retain(NonNull::from(image)));
        let note = av::av_buffer_create(
            noted.as_ptr().cast(),
            0,
            Some(forget),
            noted.as_ptr().cast(),
            av::AV_BUFFER_FLAG_READONLY,
        );
        if note.is_null() {
            drop(CFRetained::from_raw(noted));
        } else {
            raw.opaque_ref = note;
        }
        Some(frame)
    }
}

/// A decoded picture's own pixel buffer, which Metal can read as it is:
/// valid while the frame it came from lives.
#[derive(Debug, Clone, Copy)]
pub struct Surface(NonNull<c_void>);

// SAFETY: a CVPixelBuffer may be read from any thread; this is only its
// address, kept alive by the frame it came with.
unsafe impl Send for Surface {}
// SAFETY: as above.
unsafe impl Sync for Surface {}

impl Surface {
    /// The CVPixelBufferRef.
    pub fn as_ptr(&self) -> NonNull<c_void> {
        self.0
    }
}

/// The pixel buffer `frame`'s planes are, where it is one `wrap` made, or
/// shares them with one: not a frame a filter or conversion made from one,
/// which notes the buffer too but has planes of its own.
pub(crate) fn surface_of(frame: &ffmpeg::frame::Video) -> Option<Surface> {
    // SAFETY: the note's data is the pixel buffer it holds a reference to,
    // alive while the frame holds the note; reading a plane's address of a
    // buffer locked for reading changes nothing.
    unsafe {
        let raw = &*frame.as_ptr();
        if raw.opaque_ref.is_null() || raw.data[0].is_null() {
            return None;
        }
        let image = NonNull::new((*raw.opaque_ref).data.cast::<c_void>())?;
        let base = CVPixelBufferGetBaseAddressOfPlane(image.cast::<CVImageBuffer>().as_ref(), 0);
        (base.cast::<u8>() == raw.data[0]).then_some(Surface(image))
    }
}

/// `image`, macOS's NV12 or P010, copied into an FFmpeg frame of `pixel`.
fn copy(image: &CVImageBuffer, pixel: Pixel) -> Option<ffmpeg::frame::Video> {
    let (width, height) = (CVPixelBufferGetWidth(image), CVPixelBufferGetHeight(image));
    if width == 0 || height == 0 {
        return None;
    }
    let bytes = if pixel == Pixel::P010LE { 2 } else { 1 };
    let mut frame = ffmpeg::frame::Video::new(pixel, width as u32, height as u32);
    // SAFETY: the buffer is locked for reading while its two planes' rows
    // are copied, each no longer than either side's row, into the frame's
    // planes of the same shape.
    unsafe {
        if CVPixelBufferLockBaseAddress(image, CVPixelBufferLockFlags::ReadOnly) != 0 {
            return None;
        }
        let mut copied = true;
        for plane in 0..2 {
            let base = CVPixelBufferGetBaseAddressOfPlane(image, plane).cast::<u8>();
            let stride = CVPixelBufferGetBytesPerRowOfPlane(image, plane);
            let rows = CVPixelBufferGetHeightOfPlane(image, plane);
            let target_stride = frame.stride(plane);
            // Luma's samples, or chroma's in pairs, across the picture.
            let samples = if plane == 0 {
                width
            } else {
                width.div_ceil(2) * 2
            };
            let row = (samples * bytes).min(stride).min(target_stride);
            if base.is_null() {
                copied = false;
                break;
            }
            let target = frame.data_mut(plane);
            for line in 0..rows.min(target.len() / target_stride.max(1)) {
                let from = std::slice::from_raw_parts(base.add(line * stride), row);
                target[line * target_stride..line * target_stride + row].copy_from_slice(from);
            }
        }
        CVPixelBufferUnlockBaseAddress(image, CVPixelBufferLockFlags::ReadOnly);
        copied.then_some(frame)
    }
}
