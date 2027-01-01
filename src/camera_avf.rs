//! A Mac's cameras through AVFoundation itself. FFmpeg's avfoundation
//! input settles on a format a camera gives uncompressed over USB, at a
//! third of the rate a camera can: a Logitech C270 gives 1280x720 at about
//! 10 pictures a second that way, and at 30 as macOS's own NV12, which
//! macOS decodes from the camera's MJPEG, as FaceTime takes it. Here the
//! session opens the camera's NV12 format of the size wanted with the most
//! pictures a second, kept to its own frame duration, and hands each
//! picture over as it comes: copied into FFmpeg's frames for a recording
//! and the preview, or straight to VideoToolbox, coded as H.264 with
//! little delay, for a call, whose window shows them as they come too:
//! the camera's own buffers, not a copy.

#![allow(unsafe_code)]

use std::ffi::{c_int, c_void};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use dispatch2::{DispatchQueue, DispatchRetained};
use ffmpeg::format::Pixel;
use ffmpeg::software::scaling;
use ffmpeg_next as ffmpeg;
#[cfg(target_os = "ios")]
use objc2::Message;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_av_foundation::{
    AVCaptureConnection, AVCaptureDevice, AVCaptureDeviceFormat, AVCaptureDeviceInput,
    AVCaptureOutput, AVCaptureSession, AVCaptureVideoDataOutput,
    AVCaptureVideoDataOutputSampleBufferDelegate,
};
use objc2_core_foundation::{CFDictionary, CFRetained, CFString, CFType};
use objc2_core_media::{
    CMFormatDescription, CMSampleBuffer, CMTime, CMVideoFormatDescriptionGetDimensions,
    CMVideoFormatDescriptionGetH264ParameterSetAtIndex, kCMVideoCodecType_H264,
};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
    CVPixelBufferGetHeight, CVPixelBufferGetHeightOfPlane, CVPixelBufferGetPixelFormatType,
    CVPixelBufferGetWidth, CVPixelBufferGetWidthOfPlane, CVPixelBufferLockBaseAddress,
    CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    kCVImageBufferColorPrimaries_ITU_R_709_2, kCVImageBufferColorPrimariesKey,
    kCVImageBufferTransferFunction_ITU_R_709_2, kCVImageBufferTransferFunctionKey,
    kCVImageBufferYCbCrMatrix_ITU_R_601_4, kCVImageBufferYCbCrMatrix_ITU_R_709_2,
    kCVImageBufferYCbCrMatrixKey, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString};
use objc2_video_toolbox::{
    VTCompressionSession, VTEncodeInfoFlags, VTSessionSetProperty,
    kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AverageBitRate,
    kVTCompressionPropertyKey_ColorPrimaries, kVTCompressionPropertyKey_DataRateLimits,
    kVTCompressionPropertyKey_ExpectedFrameRate, kVTCompressionPropertyKey_MaxKeyFrameInterval,
    kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration,
    kVTCompressionPropertyKey_PixelTransferProperties, kVTCompressionPropertyKey_ProfileLevel,
    kVTCompressionPropertyKey_RealTime, kVTCompressionPropertyKey_TransferFunction,
    kVTCompressionPropertyKey_YCbCrMatrix, kVTEncodeFrameOptionKey_ForceKeyFrame,
    kVTPixelTransferPropertyKey_ScalingMode, kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel,
    kVTScalingMode_Letterbox, kVTVideoEncoderSpecification_EnableLowLatencyRateControl,
};

use super::{Camera, CaptureShared, Frames, camera_capture, camera_macos};
use crate::coded::{Coding, LowDelay, most_a_picture};
use crate::frame::VideoFrame;

/// macOS's NV12, video range, as cameras give it.
const NV12: u32 = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
/// The most pictures a second a camera is opened at.
const RATE: f64 = 30.0;
/// A rate at least this high counts as smooth, when choosing a format.
const SMOOTH: f64 = 25.0;
/// The size a recording's camera is opened at, at most.
const RECORDING: (u32, u32) = (1920, 1080);
const START_CODE: [u8; 4] = [0, 0, 0, 1];
/// An H.264 NAL unit's type: an IDR slice.
const IDR: u8 = 5;

/// What each picture goes to, on the session's own queue, with when it
/// came.
type Take = Box<dyn Fn(&CVPixelBuffer, Instant) + Send + Sync>;

/// Where a coder's access units go, with when their pictures were taken.
type Picture = Box<dyn FnMut(Vec<u8>, Instant) + Send>;

/// Where a call's camera shows its own pictures as they come.
pub(crate) type Shown = Box<dyn FnMut(VideoFrame) + Send>;

/// A format considered: how well it suits, by `choose`'s order, and the
/// format with the frame duration to keep it to.
type Candidate = (
    (bool, bool, bool, i64),
    Retained<AVCaptureDeviceFormat>,
    CMTime,
);

struct Ivars {
    take: Take,
    /// Keeps them upright as the phone turns.
    #[cfg(target_os = "ios")]
    level: Option<Level>,
}

define_class!(
    /// Takes the session's pictures.
    #[unsafe(super(NSObject))]
    #[name = "PlaaCameraTaker"]
    #[ivars = Ivars]
    struct Taker;

    unsafe impl NSObjectProtocol for Taker {}

    unsafe impl AVCaptureVideoDataOutputSampleBufferDelegate for Taker {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn did_output(
            &self,
            _output: &AVCaptureOutput,
            sample: &CMSampleBuffer,
            connection: &AVCaptureConnection,
        ) {
            #[cfg(target_os = "ios")]
            if let Some(level) = &self.ivars().level {
                level.follow(connection);
            }
            #[cfg(not(target_os = "ios"))]
            let _ = connection;
            // When the camera took it, as AVFoundation stamped it, else
            // now.
            // SAFETY: the sample buffer is the callback's, valid for it.
            let stamp = unsafe { sample.presentation_time_stamp() };
            let at = crate::taken::taken_ago(host_ago(stamp), Instant::now());
            // SAFETY: as above.
            if let Some(pixels) = unsafe { sample.image_buffer() } {
                (self.ivars().take)(&pixels, at);
            }
        }
    }
);

/// How long before now a sample AVFoundation stamped `time` was taken:
/// its stamps are the host clock's, which CLOCK_UPTIME_RAW reads in
/// nanoseconds. None for a stamp of no timescale or in the future.
fn host_ago(time: CMTime) -> Option<Duration> {
    if time.timescale <= 0 {
        return None;
    }
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a timespec for the call to write.
    if unsafe { libc::clock_gettime(libc::CLOCK_UPTIME_RAW, &mut now) } != 0 {
        return None;
    }
    let now = i128::from(now.tv_sec) * 1_000_000_000 + i128::from(now.tv_nsec);
    let stamp = i128::from(time.value) * 1_000_000_000 / i128::from(time.timescale);
    u64::try_from(now - stamp).ok().map(Duration::from_nanos)
}

impl Taker {
    fn new(take: Take, #[cfg(target_os = "ios")] level: Option<Level>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(Ivars {
            take,
            #[cfg(target_os = "ios")]
            level,
        });
        // SAFETY: NSObject's init, on an object just allocated.
        unsafe { msg_send![super(this), init] }
    }
}

/// A camera's pictures, as AVFoundation gives them. Dropping it stops
/// them.
struct Session {
    session: Retained<AVCaptureSession>,
    _taker: Retained<Taker>,
    _queue: DispatchRetained<DispatchQueue>,
}

// SAFETY: a capture session's methods may be called from any thread; the
// taker and queue are only kept alive here.
unsafe impl Send for Session {}

impl Session {
    /// Opens the camera named `name` at most `wanted` big, as `choose`
    /// says, handing each picture to `take`. An iPhone's stay upright as it
    /// turns where `turns`, else they stay as the phone was held at first.
    fn open(name: &str, wanted: (u32, u32), turns: bool, take: Take) -> Result<Self, String> {
        let device = camera_macos::device(name).ok_or_else(|| format!("{name} is gone"))?;
        // SAFETY: AVFoundation's capture objects, set up as its
        // documentation says: the format and frame duration set with the
        // device locked, once the session has it, taken from what the
        // format offers (another duration throws).
        unsafe {
            let (format, duration) =
                choose(&device, wanted).ok_or("the camera offers no pictures")?;
            let session = AVCaptureSession::new();
            session.beginConfiguration();
            let input = AVCaptureDeviceInput::deviceInputWithDevice_error(&device)
                .map_err(|error| error.localizedDescription().to_string())?;
            if !session.canAddInput(&input) {
                session.commitConfiguration();
                return Err("the camera cannot be opened".to_owned());
            }
            session.addInput(&input);
            let output = AVCaptureVideoDataOutput::new();
            let key: &NSString = &*(kCVPixelBufferPixelFormatTypeKey as *const CFString).cast();
            let nv12 = NSNumber::numberWithUnsignedInt(NV12);
            let nv12: &AnyObject = &nv12;
            let settings = NSDictionary::<NSString, AnyObject>::from_slices(&[key], &[nv12]);
            output.setVideoSettings(Some(&settings));
            output.setAlwaysDiscardsLateVideoFrames(true);
            #[cfg(target_os = "ios")]
            let (angle, taker) = {
                let level = Level::new(&device);
                (level.angle(), Taker::new(take, turns.then_some(level)))
            };
            #[cfg(not(target_os = "ios"))]
            let (_, taker) = (turns, Taker::new(take));
            let queue = DispatchQueue::new("run.plaa.camera", None);
            output.setSampleBufferDelegate_queue(
                Some(ProtocolObject::from_ref(&*taker)),
                Some(&queue),
            );
            if !session.canAddOutput(&output) {
                session.commitConfiguration();
                return Err("the camera's pictures cannot be taken".to_owned());
            }
            session.addOutput(&output);
            device
                .lockForConfiguration()
                .map_err(|error| error.localizedDescription().to_string())?;
            device.setActiveFormat(&format);
            device.setActiveVideoMinFrameDuration(duration);
            device.setActiveVideoMaxFrameDuration(duration);
            #[cfg(target_os = "ios")]
            if let Some(connection) = objc2_av_foundation::AVMediaTypeVideo
                .and_then(|video| output.connectionWithMediaType(video))
            {
                turn(&connection, angle);
            }
            session.commitConfiguration();
            session.startRunning();
            device.unlockForConfiguration();
            Ok(Self {
                session,
                _taker: taker,
                _queue: queue,
            })
        }
    }
}

/// How far a camera's pictures are from upright as the phone is held.
#[cfg(target_os = "ios")]
struct Level {
    level: Retained<objc2_av_foundation::AVCaptureDeviceRotationCoordinator>,
    /// Turning takes the camera a while, in which no picture may wait for it.
    queue: DispatchRetained<DispatchQueue>,
    turning: Arc<AtomicBool>,
}

#[cfg(target_os = "ios")]
impl Level {
    fn new(device: &AVCaptureDevice) -> Self {
        use objc2_av_foundation::AVCaptureDeviceRotationCoordinator as Coordinator;
        // SAFETY: a video device, and no layer that shows it.
        let level =
            unsafe { Coordinator::initWithDevice_previewLayer(Coordinator::alloc(), device, None) };
        Self {
            level,
            queue: DispatchQueue::new("run.scramble.camera-turning", None),
            turning: Arc::default(),
        }
    }

    fn angle(&self) -> f64 {
        // SAFETY: a plain query.
        unsafe { self.level.videoRotationAngleForHorizonLevelCapture() }
    }

    fn follow(&self, connection: &AVCaptureConnection) {
        let angle = self.angle();
        // SAFETY: plain queries.
        let turned = unsafe {
            connection.videoRotationAngle() != angle
                && connection.isVideoRotationAngleSupported(angle)
        };
        if !turned || self.turning.swap(true, Ordering::Relaxed) {
            return;
        }
        struct Turned(Retained<AVCaptureConnection>, Arc<AtomicBool>);
        // SAFETY: a connection may be set up from any thread, as its session may.
        unsafe impl Send for Turned {}
        let turned = Turned(connection.retain(), self.turning.clone());
        self.queue.exec_async(move || {
            let Turned(connection, turning) = { turned };
            turn(&connection, angle);
            turning.store(false, Ordering::Relaxed);
        });
    }
}

#[cfg(target_os = "ios")]
fn turn(connection: &AVCaptureConnection, angle: f64) {
    // SAFETY: an angle the connection does not take would throw, so it is asked first.
    unsafe {
        if connection.isVideoRotationAngleSupported(angle) {
            connection.setVideoRotationAngle(angle);
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: stopping a session that runs; it waits for the queue.
        unsafe { self.session.stopRunning() };
    }
}

/// The camera's NV12 format to open at most `wanted` big, with the frame
/// duration to keep it to: the format of that size, else the largest that
/// fits, else the smallest, those that come smoothly first, each at its
/// most pictures a second up to `RATE`.
///
/// # Safety
/// The device's formats are AVFoundation's.
unsafe fn choose(
    device: &AVCaptureDevice,
    wanted: (u32, u32),
) -> Option<(Retained<AVCaptureDeviceFormat>, CMTime)> {
    let mut best: Option<Candidate> = None;
    // SAFETY: plain queries of the formats the device lists.
    unsafe {
        for format in device.formats().iter() {
            let description = format.formatDescription();
            if description.media_sub_type() != NV12 {
                continue;
            }
            let size = CMVideoFormatDescriptionGetDimensions(&description);
            let size = (size.width.max(0) as u32, size.height.max(0) as u32);
            let Some((rate, duration)) = fastest(&format) else {
                continue;
            };
            let area = i64::from(size.0) * i64::from(size.1);
            let fits = size.0 <= wanted.0 && size.1 <= wanted.1;
            let key = (
                size == wanted,
                rate >= SMOOTH,
                fits,
                if fits { area } else { -area },
            );
            if best.as_ref().is_none_or(|(kept, _, _)| key > *kept) {
                best = Some((key, format, duration));
            }
        }
    }
    best.map(|(_, format, duration)| (format, duration))
}

/// A format's most pictures a second up to `RATE`, and the frame duration
/// that keeps it there: within a range that spans `RATE`, its own; else
/// the fastest single rate a range gives at most, by that range's
/// duration, as a camera's "30" may be 30.00003.
///
/// # Safety
/// The format is AVFoundation's.
unsafe fn fastest(format: &AVCaptureDeviceFormat) -> Option<(f64, CMTime)> {
    let mut best: Option<(f64, CMTime)> = None;
    // SAFETY: plain queries of the format's rate ranges.
    unsafe {
        for range in format.videoSupportedFrameRateRanges().iter() {
            let (low, high) = (range.minFrameRate(), range.maxFrameRate());
            let found = if high - low > 0.5 && low <= RATE && RATE <= high {
                (RATE, CMTime::new(1, RATE as i32))
            } else if high <= RATE + 0.5 {
                (high, range.minFrameDuration())
            } else {
                continue;
            };
            if best.as_ref().is_none_or(|(rate, _)| found.0 > *rate) {
                best = Some(found);
            }
        }
    }
    best
}

/// A camera's pictures, made FFmpeg frames as they come, into `Frames`,
/// with its preview kept up, for a recording.
pub(super) struct Capture {
    _session: Session,
}

/// FFmpeg's scaler for the preview, as the session's queue uses it, one
/// picture at a time.
struct Previewer(Option<((u32, u32, Pixel), scaling::Context)>);

// SAFETY: FFmpeg's scaling context may be used on any thread, one at a
// time, as the mutex holding it sees to.
unsafe impl Send for Previewer {}

impl Capture {
    pub(super) fn open(
        camera: &Camera,
        frames: Arc<Frames>,
        shared: Arc<CaptureShared>,
    ) -> Result<Self, String> {
        let previewer = Mutex::new(Previewer(None));
        let count = AtomicU64::new(0);
        let take: Take = Box::new(move |pixels: &CVPixelBuffer, at: Instant| {
            let Some(frame) = nv12_frame(pixels) else {
                return;
            };
            let shape = (frame.width(), frame.height(), frame.format());
            *shared.size.lock().unwrap_or_else(PoisonError::into_inner) = Some((shape.0, shape.1));
            let count = count.fetch_add(1, Ordering::Relaxed) + 1;
            let preview = {
                let mut previewer = previewer.lock().unwrap_or_else(PoisonError::into_inner);
                camera_capture::preview(&frame, shape, &mut previewer.0, count)
            };
            if let Some(preview) = preview {
                *shared
                    .preview
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(preview));
            }
            if frames.wanted(at) {
                frames.push(at, frame);
            }
        });
        Ok(Self {
            _session: Session::open(&camera.id, RECORDING, false, take)?,
        })
    }
}

/// `pixels`, macOS's NV12, as a picture to show as it is: its planes are
/// the camera's own buffer, which Metal reads as it is, held while the
/// picture lives.
fn ready_frame(pixels: &CVPixelBuffer) -> Option<VideoFrame> {
    if CVPixelBufferGetPixelFormatType(pixels) != NV12 {
        return None;
    }
    let mut frame = crate::decode::wrap_pixels(pixels, Pixel::NV12)?;
    frame.set_color_space(matrix_of(pixels));
    let aspect = f64::from(frame.width()) / f64::from(frame.height().max(1));
    VideoFrame::wrap(frame, 0, 0.0, aspect, 0).ok()
}

/// The YCbCr matrix `pixels` are marked with, as FFmpeg names it.
fn matrix_of(pixels: &CVPixelBuffer) -> ffmpeg::color::Space {
    // SAFETY: Core Video's constant keys and values, and an attachment of
    // a buffer the caller holds, with no mode asked for.
    unsafe {
        let Some(matrix) = pixels.attachment(kCVImageBufferYCbCrMatrixKey, ptr::null_mut()) else {
            return ffmpeg::color::Space::Unspecified;
        };
        let is = |value: &CFString| {
            let value: &CFType = value;
            *matrix == *value
        };
        if is(kCVImageBufferYCbCrMatrix_ITU_R_709_2) {
            ffmpeg::color::Space::BT709
        } else if is(kCVImageBufferYCbCrMatrix_ITU_R_601_4) {
            ffmpeg::color::Space::SMPTE170M
        } else {
            ffmpeg::color::Space::Unspecified
        }
    }
}

/// `pixels`, macOS's NV12, copied into an FFmpeg frame.
fn nv12_frame(pixels: &CVPixelBuffer) -> Option<ffmpeg::frame::Video> {
    let (width, height) = (
        CVPixelBufferGetWidth(pixels),
        CVPixelBufferGetHeight(pixels),
    );
    if CVPixelBufferGetPixelFormatType(pixels) != NV12 || width == 0 || height == 0 {
        return None;
    }
    let mut frame = ffmpeg::frame::Video::new(Pixel::NV12, width as u32, height as u32);
    // SAFETY: the buffer is locked for reading while its planes' rows are
    // copied, each as long and as far apart as it says, into the frame's
    // planes of the same shape.
    unsafe {
        if CVPixelBufferLockBaseAddress(pixels, CVPixelBufferLockFlags::ReadOnly) != 0 {
            return None;
        }
        let mut copied = true;
        for plane in 0..2 {
            let base = CVPixelBufferGetBaseAddressOfPlane(pixels, plane).cast::<u8>();
            let stride = CVPixelBufferGetBytesPerRowOfPlane(pixels, plane);
            let rows = CVPixelBufferGetHeightOfPlane(pixels, plane);
            // The chroma plane's samples come in pairs.
            let row = CVPixelBufferGetWidthOfPlane(pixels, plane) * if plane == 0 { 1 } else { 2 };
            let target_stride = frame.stride(plane);
            if base.is_null() || stride < row || target_stride < row {
                copied = false;
                break;
            }
            let target = frame.data_mut(plane);
            let rows = rows.min(target.len() / target_stride);
            for line in 0..rows {
                let from = std::slice::from_raw_parts(base.add(line * stride), row);
                target[line * target_stride..line * target_stride + row].copy_from_slice(from);
            }
        }
        CVPixelBufferUnlockBaseAddress(pixels, CVPixelBufferLockFlags::ReadOnly);
        copied.then_some(frame)
    }
}

/// Where the coder's pictures go: each H.264 access unit in Annex B, with
/// when its picture was taken.
struct Out {
    picture: Mutex<Picture>,
    /// The moment presentation times count from.
    base: Instant,
    /// The pictures' size and rate, which their level is checked against.
    size: (u32, u32),
    rate: u32,
    /// The most octets a picture may take, [`most_a_picture`].
    most: usize,
    /// A picture was larger, so those after it are left out until a key
    /// picture.
    broken: AtomicBool,
    /// The next picture coded is to be a key picture.
    want_key: AtomicBool,
    /// The first key picture's level was checked.
    checked: AtomicBool,
}

impl Out {
    fn new(picture: Picture, base: Instant, size: (u32, u32), rate: u32) -> Self {
        Self {
            picture: Mutex::new(picture),
            base,
            size,
            rate,
            most: most_a_picture(rate),
            broken: AtomicBool::new(false),
            want_key: AtomicBool::new(false),
            checked: AtomicBool::new(false),
        }
    }
}

/// VideoToolbox coding a camera's pictures as H.264 with little delay: in
/// real time, in the Constrained Baseline profile the Basic Video Profile
/// has, so no pictures reordered, and a key picture each second.
struct Coder {
    session: CFRetained<VTCompressionSession>,
    /// What the session's callback was given, released once it is gone.
    out: *const Out,
    rate: u32,
    /// Whether the stream says its pictures' colours yet.
    tagged: AtomicBool,
}

// SAFETY: a compression session may be used from any thread, and `out`
// is shared with its callback, which only reads it through a mutex.
unsafe impl Send for Coder {}

impl Coder {
    /// A session for pictures `size` big, at `rate` a second and about
    /// `bits` a second: one with low-latency rate control where macOS has
    /// it, else an ordinary one.
    fn open(size: (u32, u32), rate: u32, bits: usize, out: &Arc<Out>) -> Result<Self, String> {
        let (width, height) = (
            i32::try_from(size.0).map_err(|_| "too wide")?,
            i32::try_from(size.1).map_err(|_| "too tall")?,
        );
        // SAFETY: VideoToolbox's session made with a callback of its type,
        // whose reference is an `Out` kept alive until the session is
        // invalidated; its properties set with values of their types,
        // Foundation's toll-free bridged to Core Foundation's.
        unsafe {
            let low_latency: &NSString =
                &*(kVTVideoEncoderSpecification_EnableLowLatencyRateControl as *const CFString)
                    .cast();
            let yes = NSNumber::numberWithBool(true);
            let yes: &AnyObject = &yes;
            let specification =
                NSDictionary::<NSString, AnyObject>::from_slices(&[low_latency], &[yes]);
            let specification: &CFDictionary =
                &*(&*specification as *const NSDictionary<NSString, AnyObject>).cast();
            let mut last = 0;
            for specification in [Some(specification), None] {
                let refcon = Arc::into_raw(out.clone());
                let mut session: *mut VTCompressionSession = ptr::null_mut();
                let status = VTCompressionSession::create(
                    None,
                    width,
                    height,
                    kCMVideoCodecType_H264,
                    specification,
                    None,
                    None,
                    Some(coded),
                    refcon.cast_mut().cast(),
                    NonNull::from(&mut session),
                );
                let Some(session) = NonNull::new(session).filter(|_| status == 0) else {
                    drop(Arc::from_raw(refcon));
                    last = status;
                    continue;
                };
                let coder = Self {
                    session: CFRetained::from_raw(session),
                    out: refcon,
                    rate,
                    tagged: AtomicBool::new(false),
                };
                coder.set(
                    kVTCompressionPropertyKey_RealTime,
                    &NSNumber::numberWithBool(true),
                );
                coder.set(
                    kVTCompressionPropertyKey_AllowFrameReordering,
                    &NSNumber::numberWithBool(false),
                );
                coder.set(
                    kVTCompressionPropertyKey_ProfileLevel,
                    &*(kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel as *const CFString)
                        .cast::<NSString>(),
                );
                let rate = NSNumber::numberWithUnsignedInt(rate);
                coder.set(kVTCompressionPropertyKey_MaxKeyFrameInterval, &rate);
                // A key picture each second, however few pictures the camera gives.
                coder.set(
                    kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration,
                    &NSNumber::numberWithDouble(1.0),
                );
                coder.set(kVTCompressionPropertyKey_ExpectedFrameRate, &rate);
                coder.set(
                    kVTCompressionPropertyKey_AverageBitRate,
                    &NSNumber::numberWithUnsignedInteger(bits),
                );
                // No picture past its share of the reservation, a frame period's (BV-14).
                let most = NSNumber::numberWithUnsignedInteger(most_a_picture(coder.rate));
                let period = NSNumber::numberWithDouble(1.0 / f64::from(coder.rate.max(1)));
                coder.set(
                    kVTCompressionPropertyKey_DataRateLimits,
                    &NSArray::from_slice(&[&*most, &*period]),
                );
                // A camera's pictures of another size or shape scaled into the session's, between black bars.
                let scaling: &NSString =
                    &*(kVTPixelTransferPropertyKey_ScalingMode as *const CFString).cast();
                let letterbox: &AnyObject = &*(kVTScalingMode_Letterbox as *const CFString).cast();
                coder.set(
                    kVTCompressionPropertyKey_PixelTransferProperties,
                    &NSDictionary::<NSString, AnyObject>::from_slices(&[scaling], &[letterbox]),
                );
                return Ok(coder);
            }
            Err(format!("VideoToolbox would not code H.264 (status {last})"))
        }
    }

    /// Sets the session's property `key` to `value`; one it does not take
    /// is left as it was.
    ///
    /// # Safety
    /// `value` must be of the type the property takes.
    unsafe fn set(&self, key: &CFString, value: &NSObject) {
        // SAFETY: Foundation's objects are Core Foundation's, toll-free
        // bridged; the caller gives the value the property's type.
        unsafe {
            let value: &CFType = &*(value as *const NSObject).cast();
            let session: &CFType = (*self.session).as_ref();
            let _ = VTSessionSetProperty(session, key, Some(value));
        }
    }

    /// Has the stream say the colours of `pixels`, as the camera marks
    /// them, BT.709's where it marks none, before its first picture: the
    /// primaries, transfer function and YCbCr matrix in its parameter
    /// sets.
    fn tag(&self, pixels: &CVPixelBuffer) {
        // SAFETY: Core Video's and VideoToolbox's constant keys and
        // values, an attachment of a buffer the caller holds, with no mode
        // asked for, and the session's properties set with values of the
        // types they take, the buffer's own attachments for its colours.
        unsafe {
            for (attachment, property, unsaid) in [
                (
                    kCVImageBufferColorPrimariesKey,
                    kVTCompressionPropertyKey_ColorPrimaries,
                    kCVImageBufferColorPrimaries_ITU_R_709_2,
                ),
                (
                    kCVImageBufferTransferFunctionKey,
                    kVTCompressionPropertyKey_TransferFunction,
                    kCVImageBufferTransferFunction_ITU_R_709_2,
                ),
                (
                    kCVImageBufferYCbCrMatrixKey,
                    kVTCompressionPropertyKey_YCbCrMatrix,
                    kCVImageBufferYCbCrMatrix_ITU_R_709_2,
                ),
            ] {
                let marked = pixels.attachment(attachment, ptr::null_mut());
                let value: &CFType = marked.as_deref().unwrap_or(unsaid);
                let session: &CFType = (*self.session).as_ref();
                let _ = VTSessionSetProperty(session, property, Some(value));
            }
        }
    }

    /// Codes `pixels`, taken at `at`; the callback hands its access unit
    /// over.
    fn code(&self, pixels: &CVPixelBuffer, at: Instant) {
        if !self.tagged.swap(true, Ordering::Relaxed) {
            self.tag(pixels);
        }
        // SAFETY: `out` lives as long as the session.
        let base = unsafe { (*self.out).base };
        let nanos =
            i64::try_from(at.saturating_duration_since(base).as_nanos()).unwrap_or(i64::MAX);
        // SAFETY: `out` lives as long as the session.
        let key = unsafe { (*self.out).want_key.swap(false, Ordering::Relaxed) };
        // SAFETY: a picture the session scales to its size, with its time
        // in nanoseconds and a frame's duration, and where a key picture
        // is wanted, VideoToolbox's option for one, a Foundation dictionary
        // toll-free bridged to Core Foundation's.
        unsafe {
            let force: &NSString =
                &*(kVTEncodeFrameOptionKey_ForceKeyFrame as *const CFString).cast();
            let yes = NSNumber::numberWithBool(true);
            let yes: &AnyObject = &yes;
            let options =
                key.then(|| NSDictionary::<NSString, AnyObject>::from_slices(&[force], &[yes]));
            let options: Option<&CFDictionary> = options
                .as_deref()
                .map(|options| &*(options as *const NSDictionary<NSString, AnyObject>).cast());
            let _ = self.session.encode_frame(
                pixels,
                CMTime::new(nanos, 1_000_000_000),
                CMTime::new(1, self.rate.max(1) as i32),
                options,
                ptr::null_mut(),
                ptr::null_mut(),
            );
        }
    }
}

impl Drop for Coder {
    fn drop(&mut self) {
        // SAFETY: invalidating the session ends its callbacks, after which
        // the reference it was given is released.
        unsafe {
            self.session.invalidate();
            drop(Arc::from_raw(self.out));
        }
    }
}

/// VideoToolbox's callback with a coded picture.
unsafe extern "C-unwind" fn coded(
    refcon: *mut c_void,
    _frame: *mut c_void,
    status: i32,
    flags: VTEncodeInfoFlags,
    sample: *mut CMSampleBuffer,
) {
    if status != 0 || sample.is_null() || flags.contains(VTEncodeInfoFlags::FrameDropped) {
        return;
    }
    // SAFETY: the reference is the `Out` the session was made with, and
    // the sample VideoToolbox's, both valid for the call.
    unsafe {
        let out = &*refcon.cast::<Out>();
        let sample = &*sample;
        let Some((data, key)) = annex_b(sample) else {
            return;
        };
        // Over its share of the reservation, it would run into the next picture's time (BV-14); those after it need it, so they wait for a key picture, which the next is made.
        if data.len() > out.most {
            out.broken.store(true, Ordering::Relaxed);
            out.want_key.store(true, Ordering::Relaxed);
            return;
        }
        if !key && out.broken.load(Ordering::Relaxed) {
            return;
        }
        if key {
            out.broken.store(false, Ordering::Relaxed);
            let (width, height) = out.size;
            if !out.checked.swap(true, Ordering::Relaxed)
                && let Some(sps) = crate::h264::sps(&data)
                && !sps.basic_video_at(width, height, out.rate)
            {
                eprintln!(
                    "plaa: VideoToolbox coded {sps:?}, not Constrained Baseline at the level {width}x{height} at {} a second needs",
                    out.rate
                );
            }
        }
        let time = sample.presentation_time_stamp();
        let nanos = if time.timescale > 0 {
            (i128::from(time.value) * 1_000_000_000 / i128::from(time.timescale)).max(0) as u64
        } else {
            0
        };
        let at = out.base + Duration::from_nanos(nanos);
        let mut picture = out.picture.lock().unwrap_or_else(PoisonError::into_inner);
        picture(data, at);
    }
}

/// A coded sample's access unit in Annex B, the parameter sets before a
/// key picture's, from the lengths VideoToolbox puts before each NAL unit,
/// and whether it holds a key picture.
///
/// # Safety
/// `sample` must be VideoToolbox's, of H.264.
unsafe fn annex_b(sample: &CMSampleBuffer) -> Option<(Vec<u8>, bool)> {
    // SAFETY: the sample's data and format description, read as Core
    // Media documents them.
    unsafe {
        let block = sample.data_buffer()?;
        let length = block.data_length();
        let mut avcc = vec![0u8; length];
        if block.copy_data_bytes(0, length, NonNull::new(avcc.as_mut_ptr())?.cast()) != 0 {
            return None;
        }
        let description: CFRetained<CMFormatDescription> = sample.format_description()?;
        let (mut sets, mut header): (usize, c_int) = (0, 0);
        CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
            &description,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut sets,
            &mut header,
        );
        let header = usize::try_from(header)
            .ok()
            .filter(|header| (1..=4).contains(header))?;
        let mut units = Vec::new();
        let mut at = 0;
        while at + header <= length {
            let size = avcc[at..at + header]
                .iter()
                .fold(0usize, |size, &byte| (size << 8) | usize::from(byte));
            at += header;
            if size == 0 || at + size > length {
                break;
            }
            units.push(&avcc[at..at + size]);
            at += size;
        }
        let key = units
            .iter()
            .any(|unit| unit.first().is_some_and(|&byte| byte & 0x1f == IDR));
        let mut out = Vec::with_capacity(length + 64);
        if key {
            for index in 0..sets {
                let (mut set, mut size): (*const u8, usize) = (ptr::null(), 0);
                if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    &description,
                    index,
                    &mut set,
                    &mut size,
                    ptr::null_mut(),
                    ptr::null_mut(),
                ) == 0
                    && !set.is_null()
                {
                    out.extend_from_slice(&START_CODE);
                    out.extend_from_slice(std::slice::from_raw_parts(set, size));
                }
            }
        }
        for unit in units {
            out.extend_from_slice(&START_CODE);
            out.extend_from_slice(unit);
        }
        (!out.is_empty()).then_some((out, key))
    }
}

/// FFmpeg's JPEG coding of a camera's pictures, or their raw lines, on the session's queue.
struct Jpegs(LowDelay);

// SAFETY: FFmpeg's encoder and scaler may be used on any thread, one at a
// time, as the mutex holding them sees to.
unsafe impl Send for Jpegs {}

/// A camera coded as its pictures come, for a call: as H.264 by
/// VideoToolbox, with no FFmpeg between them, or as MJPEG or raw
/// pictures by FFmpeg. Dropping it stops both.
pub(crate) struct Encoding {
    _session: Option<Session>,
    coder: Arc<Mutex<Option<Coder>>>,
}

impl Encoding {
    /// Opens `camera` at most `size` big, at most `rate` pictures a
    /// second, coded in `coding` at about `bits` a second, handing
    /// `picture` each access unit in Annex B, each JPEG or each raw
    /// picture's lines with when its picture was taken, and `shown`, if
    /// any, each picture as it comes, for this side's own. Pictures of
    /// each coding are `size` big, a camera's of another size scaled into
    /// it with their shape kept.
    pub(crate) fn open(
        camera: &Camera,
        coding: Coding,
        size: (u32, u32),
        rate: u32,
        bits: usize,
        picture: impl FnMut(Vec<u8>, Instant) + Send + 'static,
        shown: Option<Shown>,
    ) -> Result<Self, String> {
        let out = Arc::new(Out::new(Box::new(picture), Instant::now(), size, rate));
        let coder: Arc<Mutex<Option<Coder>>> = Arc::new(Mutex::new(None));
        let failed = Arc::new(Mutex::new(false));
        let shown = shown.map(Mutex::new);
        let jpegs: Mutex<Option<Jpegs>> = Mutex::new(None);
        let take: Take = {
            let coder = coder.clone();
            Box::new(move |pixels: &CVPixelBuffer, at: Instant| {
                if let Some(shown) = &shown
                    && let Some(frame) = ready_frame(pixels)
                {
                    (shown.lock().unwrap_or_else(PoisonError::into_inner))(frame);
                }
                if coding != Coding::H264 {
                    let Some(mut frame) = nv12_frame(pixels) else {
                        return;
                    };
                    // Its matrix, which the JPEGs' BT.601 or raw pictures' BT.709 is made from.
                    frame.set_color_space(matrix_of(pixels));
                    frame.set_color_range(ffmpeg::color::Range::MPEG);
                    let mut jpegs = jpegs.lock().unwrap_or_else(PoisonError::into_inner);
                    if jpegs.is_none() {
                        let mut failed = failed.lock().unwrap_or_else(PoisonError::into_inner);
                        if *failed {
                            return;
                        }
                        match LowDelay::open(coding, size, rate, bits) {
                            Ok(opened) => *jpegs = Some(Jpegs(opened)),
                            Err(error) => {
                                eprintln!("plaa: {error}");
                                *failed = true;
                                return;
                            }
                        }
                    }
                    if let Some(Jpegs(coder)) = jpegs.as_mut() {
                        for (jpeg, _) in coder.code(&frame) {
                            (out.picture.lock().unwrap_or_else(PoisonError::into_inner))(jpeg, at);
                        }
                    }
                    return;
                }
                let mut coder = coder.lock().unwrap_or_else(PoisonError::into_inner);
                if coder.is_none() {
                    let mut failed = failed.lock().unwrap_or_else(PoisonError::into_inner);
                    if *failed {
                        return;
                    }
                    match Coder::open(size, rate, bits, &out) {
                        Ok(opened) => *coder = Some(opened),
                        Err(error) => {
                            eprintln!("plaa: {error}");
                            *failed = true;
                            return;
                        }
                    }
                }
                if let Some(coder) = coder.as_ref() {
                    coder.code(pixels, at);
                }
            })
        };
        let session = Session::open(&camera.id, size, true, take)?;
        Ok(Self {
            _session: Some(session),
            coder,
        })
    }
}

impl Drop for Encoding {
    fn drop(&mut self) {
        // The pictures stop, then the coder goes.
        self._session = None;
        self.coder
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }
}

#[cfg(test)]
mod tests {
    use objc2_core_media::kCMTimeInvalid;
    use objc2_core_video::{CVAttachmentMode, CVPixelBufferCreate};

    use super::*;

    #[test]
    fn a_call_is_coded_in_constrained_baseline() {
        let units = Arc::new(Mutex::new(Vec::new()));
        let kept = units.clone();
        let out = Arc::new(Out::new(
            Box::new(move |unit, _| {
                kept.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(unit);
            }),
            Instant::now(),
            (1280, 720),
            30,
        ));
        let coder = match Coder::open((1280, 720), 30, 4_000_000, &out) {
            Ok(coder) => coder,
            Err(error) => {
                eprintln!("no VideoToolbox H.264 here to test with: {error}");
                return;
            }
        };
        for _ in 0..5 {
            let mut pixels: *mut CVPixelBuffer = ptr::null_mut();
            // SAFETY: an NV12 buffer of the session's size, made here and
            // released as it drops.
            let pixels = unsafe {
                let status =
                    CVPixelBufferCreate(None, 1280, 720, NV12, None, NonNull::from(&mut pixels));
                assert_eq!(status, 0);
                CFRetained::from_raw(NonNull::new(pixels).expect("a pixel buffer"))
            };
            coder.code(&pixels, Instant::now());
        }
        // SAFETY: the session lives until the coder drops.
        unsafe {
            coder.session.complete_frames(kCMTimeInvalid);
        }
        let units = units.lock().unwrap_or_else(PoisonError::into_inner);
        let first = units.first().expect("a coded picture");
        let sps = crate::h264::sps(first).expect("an SPS before the first picture");
        assert!(sps.basic_video_at(1280, 720, 30), "{sps:?}");
    }

    #[test]
    fn a_key_picture_comes_each_second_at_half_the_rate() {
        let units = Arc::new(Mutex::new(Vec::new()));
        let kept = units.clone();
        let base = Instant::now();
        let out = Arc::new(Out::new(
            Box::new(move |unit, _| {
                kept.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(unit);
            }),
            base,
            (1280, 720),
            30,
        ));
        let coder = match Coder::open((1280, 720), 30, 4_000_000, &out) {
            Ok(coder) => coder,
            Err(error) => {
                eprintln!("no VideoToolbox H.264 here to test with: {error}");
                return;
            }
        };
        // Pictures 15 a second, half the rate the session expects, for 3 seconds.
        for index in 0..45u64 {
            let mut pixels: *mut CVPixelBuffer = ptr::null_mut();
            // SAFETY: an NV12 buffer of the session's size, made here and
            // released as it drops.
            let pixels = unsafe {
                let status =
                    CVPixelBufferCreate(None, 1280, 720, NV12, None, NonNull::from(&mut pixels));
                assert_eq!(status, 0);
                CFRetained::from_raw(NonNull::new(pixels).expect("a pixel buffer"))
            };
            coder.code(&pixels, base + Duration::from_millis(index * 1000 / 15));
        }
        // SAFETY: the session lives until the coder drops.
        unsafe {
            coder.session.complete_frames(kCMTimeInvalid);
        }
        let units = units.lock().unwrap_or_else(PoisonError::into_inner);
        let keys: Vec<usize> = units
            .iter()
            .enumerate()
            .filter(|(_, unit)| crate::h264::sps(unit).is_some())
            .map(|(index, _)| index)
            .collect();
        assert_eq!(keys.first(), Some(&0));
        // 15 pictures a second: a key at least every 15.
        assert!(
            keys.windows(2).all(|pair| pair[1] - pair[0] <= 15),
            "keys at {keys:?}"
        );
        assert!(
            units.len() - keys.last().expect("a key") <= 15,
            "keys at {keys:?} of {}",
            units.len()
        );
    }

    /// An NV12 picture `width` by `height`, all of luma `luma` and no colour.
    fn filled(width: usize, height: usize, luma: u8) -> CFRetained<CVPixelBuffer> {
        let mut pixels: *mut CVPixelBuffer = ptr::null_mut();
        // SAFETY: an NV12 buffer made here, locked while each plane is
        // written, as many rows as it has, each as far apart as it says.
        unsafe {
            let status =
                CVPixelBufferCreate(None, width, height, NV12, None, NonNull::from(&mut pixels));
            assert_eq!(status, 0);
            let pixels = CFRetained::from_raw(NonNull::new(pixels).expect("a pixel buffer"));
            assert_eq!(
                CVPixelBufferLockBaseAddress(&pixels, CVPixelBufferLockFlags::empty()),
                0
            );
            for (plane, value) in [(0, luma), (1, 128)] {
                let base = CVPixelBufferGetBaseAddressOfPlane(&pixels, plane).cast::<u8>();
                let stride = CVPixelBufferGetBytesPerRowOfPlane(&pixels, plane);
                let rows = CVPixelBufferGetHeightOfPlane(&pixels, plane);
                assert!(!base.is_null());
                ptr::write_bytes(base, value, stride * rows);
            }
            CVPixelBufferUnlockBaseAddress(&pixels, CVPixelBufferLockFlags::empty());
            pixels
        }
    }

    /// The access units a test's coder hands over.
    type Units = Arc<Mutex<Vec<Vec<u8>>>>;

    /// A coder at 720p30 for tests, and the access units it hands over.
    fn test_coder() -> Option<(Arc<Out>, Coder, Units)> {
        let units = Arc::new(Mutex::new(Vec::new()));
        let kept = units.clone();
        let out = Arc::new(Out::new(
            Box::new(move |unit, _| {
                kept.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(unit);
            }),
            Instant::now(),
            (1280, 720),
            30,
        ));
        match Coder::open((1280, 720), 30, 4_000_000, &out) {
            Ok(coder) => Some((out, coder, units)),
            Err(error) => {
                eprintln!("no VideoToolbox H.264 here to test with: {error}");
                None
            }
        }
    }

    #[test]
    fn a_4_3_camera_is_coded_at_720p_between_bars_at_the_sides() {
        let Some((_out, coder, units)) = test_coder() else {
            return;
        };
        for _ in 0..5 {
            coder.code(&filled(640, 480, 200), Instant::now());
        }
        // SAFETY: the session is open.
        unsafe {
            coder.session.complete_frames(kCMTimeInvalid);
        }
        let units = units.lock().unwrap_or_else(PoisonError::into_inner);
        let picture = crate::coded::first_decoded(&units).expect("a decoded picture");
        assert_eq!((picture.width(), picture.height()), (1280, 720));
        // 4:3 in 720 lines is 960 wide, between bars 160 wide.
        let row = &picture.data(0)[360 * picture.stride(0)..];
        assert!(row[640] > 150, "the middle is {}", row[640]);
        assert!(row[40] < 40, "the left bar is {}", row[40]);
        assert!(row[1240] < 40, "the right bar is {}", row[1240]);
    }

    #[test]
    fn after_a_picture_left_out_the_next_is_a_key() {
        let Some((out, coder, units)) = test_coder() else {
            return;
        };
        let code = |count: usize| {
            for _ in 0..count {
                coder.code(&filled(1280, 720, 100), Instant::now());
            }
            // SAFETY: the session is open.
            unsafe {
                coder.session.complete_frames(kCMTimeInvalid);
            }
        };
        let is_key = |index: usize| {
            units
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(index)
                .map(|unit| crate::h264::sps(unit).is_some())
        };
        code(3);
        let first = units.lock().unwrap_or_else(PoisonError::into_inner).len();
        assert!(first > 0, "nothing coded");
        // Not asked for, the next picture is no key, though the session was flushed.
        code(3);
        assert_eq!(is_key(first), Some(false));
        let before = units.lock().unwrap_or_else(PoisonError::into_inner).len();
        // As the callback leaves it after a picture too large.
        out.broken.store(true, Ordering::Relaxed);
        out.want_key.store(true, Ordering::Relaxed);
        code(3);
        assert_eq!(is_key(before), Some(true), "the picture after one left out");
    }

    /// The colours the H.264 of five pictures says, a session's for the
    /// size made, each picture given the matrix `matrix` where it says one.
    fn coded_colours(matrix: Option<&CFString>) -> Option<ffmpeg::frame::Video> {
        let units = Arc::new(Mutex::new(Vec::new()));
        let kept = units.clone();
        let out = Arc::new(Out::new(
            Box::new(move |unit, _| {
                kept.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(unit);
            }),
            Instant::now(),
            (1280, 720),
            30,
        ));
        let coder = match Coder::open((1280, 720), 30, 4_000_000, &out) {
            Ok(coder) => coder,
            Err(error) => {
                eprintln!("no VideoToolbox H.264 here to test with: {error}");
                return None;
            }
        };
        for _ in 0..5 {
            let mut pixels: *mut CVPixelBuffer = ptr::null_mut();
            // SAFETY: an NV12 buffer of the session's size, made here and
            // released as it drops, marked with a matrix of Core Video's.
            let pixels = unsafe {
                let status =
                    CVPixelBufferCreate(None, 1280, 720, NV12, None, NonNull::from(&mut pixels));
                assert_eq!(status, 0);
                let pixels = CFRetained::from_raw(NonNull::new(pixels).expect("a pixel buffer"));
                if let Some(matrix) = matrix {
                    pixels.set_attachment(
                        kCVImageBufferYCbCrMatrixKey,
                        matrix,
                        CVAttachmentMode::ShouldPropagate,
                    );
                }
                pixels
            };
            coder.code(&pixels, Instant::now());
        }
        // SAFETY: the session lives until the coder drops.
        unsafe {
            coder.session.complete_frames(kCMTimeInvalid);
        }
        let units = units.lock().unwrap_or_else(PoisonError::into_inner);
        Some(crate::coded::first_decoded(&units).expect("a decoded picture"))
    }

    #[test]
    fn a_calls_h264_says_its_cameras_colours() {
        use ffmpeg::color::{Primaries, Space, TransferCharacteristic};
        // A camera that marks no colours: BT.709's.
        let Some(unmarked) = coded_colours(None) else {
            return;
        };
        assert_eq!(unmarked.color_space(), Space::BT709);
        assert_eq!(unmarked.color_primaries(), Primaries::BT709);
        assert_eq!(
            unmarked.color_transfer_characteristic(),
            TransferCharacteristic::BT709
        );
        // SAFETY: Core Video's constant value.
        let bt601 = unsafe { kCVImageBufferYCbCrMatrix_ITU_R_601_4 };
        let marked = coded_colours(Some(bt601)).expect("a decoded picture");
        assert!(
            matches!(marked.color_space(), Space::SMPTE170M | Space::BT470BG),
            "{:?}",
            marked.color_space()
        );
    }
}
