use std::sync::mpsc::{Sender, channel};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{Bool, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_av_foundation::{
    AVAuthorizationStatus, AVCaptureAudioDataOutput, AVCaptureAudioDataOutputSampleBufferDelegate,
    AVCaptureConnection, AVCaptureDevice, AVCaptureDeviceFormat, AVCaptureDeviceInput,
    AVCaptureDevicePosition, AVCaptureDeviceTypeBuiltInWideAngleCamera, AVCaptureOutput,
    AVCaptureSession, AVCaptureVideoDataOutput, AVCaptureVideoDataOutputSampleBufferDelegate,
    AVMediaType, AVMediaTypeAudio, AVMediaTypeVideo,
};
use objc2_core_media::{
    CMClock, CMClockOrTimebase, CMSampleBuffer, CMSyncConvertTime, CMTime,
    CMVideoFormatDescriptionGetDimensions,
};
use objc2_core_video::{CVPixelBuffer, CVPixelBufferGetHeight, CVPixelBufferGetWidth};

use super::{known, pixels};
use crate::{Error, Frames, Result, fitted};

/// What a session heard or saw.
pub enum Taken<'a> {
    Sound(&'a CMSampleBuffer),
    Picture(&'a CVPixelBuffer),
}

/// Told of each sample, with its time by the device's clock.
pub type Take = Box<dyn FnMut(Taken, CMTime) + Send>;

struct Ivars {
    take: Mutex<Option<Take>>,
    clock: Retained<AVCaptureSession>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "ScrambleClipsTaker"]
    #[ivars = Ivars]
    struct Taker;

    unsafe impl NSObjectProtocol for Taker {}

    unsafe impl AVCaptureAudioDataOutputSampleBufferDelegate for Taker {}

    unsafe impl AVCaptureVideoDataOutputSampleBufferDelegate for Taker {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn took(
            &self,
            _output: &AVCaptureOutput,
            sample: &CMSampleBuffer,
            _connection: &AVCaptureConnection,
        ) {
            // SAFETY: the sample is whole while this runs, and the clocks are read alone.
            unsafe {
                let time = sample.presentation_time_stamp();
                let clock = self.ivars().clock.synchronizationClock();
                let time = clock.map_or(time, |clock| {
                    CMSyncConvertTime(time, of(&clock), of(&CMClock::host_time_clock()))
                });
                let picture = sample.image_buffer();
                let taken = picture
                    .as_ref()
                    .map_or(Taken::Sound(sample), |picture| Taken::Picture(picture));
                let mut take = self
                    .ivars()
                    .take
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if let Some(take) = &mut *take {
                    take(taken, time);
                }
            }
        }
    }
);

fn of(clock: &CMClock) -> &CMClockOrTimebase {
    clock.as_ref()
}

/// Asks the person once, and waits for the answer.
pub fn allowed(kind: Option<&'static AVMediaType>) -> bool {
    let kind = known(kind);
    // SAFETY: the block may be called from any thread.
    unsafe {
        match AVCaptureDevice::authorizationStatusForMediaType(kind) {
            AVAuthorizationStatus::Authorized => return true,
            AVAuthorizationStatus::NotDetermined => {}
            _ => return false,
        }
        let (answer, answered) = channel();
        let ask = block2::RcBlock::new(move |granted: Bool| {
            let _ = answer.send(granted.as_bool());
        });
        AVCaptureDevice::requestAccessForMediaType_completionHandler(kind, &ask);
        answered.recv() == Ok(true)
    }
}

pub fn may_see() -> bool {
    // SAFETY: AVFoundation's name for pictures never changes.
    allowed(unsafe { AVMediaTypeVideo })
}

pub fn may_hear() -> bool {
    // SAFETY: AVFoundation's name for sound never changes.
    allowed(unsafe { AVMediaTypeAudio })
}

fn camera(front: bool) -> Option<Retained<AVCaptureDevice>> {
    let position = if front {
        AVCaptureDevicePosition::Front
    } else {
        AVCaptureDevicePosition::Back
    };
    // SAFETY: AVFoundation's names never change.
    unsafe {
        AVCaptureDevice::defaultDeviceWithDeviceType_mediaType_position(
            AVCaptureDeviceTypeBuiltInWideAngleCamera,
            AVMediaTypeVideo,
            position,
        )
        .or_else(|| AVCaptureDevice::defaultDeviceWithMediaType(known(AVMediaTypeVideo)))
    }
}

/// Whether that camera sees the person, who wants to see what a mirror would show.
pub fn mirrors(front: bool) -> bool {
    // SAFETY: it only reads.
    camera(front)
        .is_some_and(|camera| unsafe { camera.position() } == AVCaptureDevicePosition::Front)
}

fn size_of(format: &AVCaptureDeviceFormat) -> (u32, u32) {
    // SAFETY: a camera's format describes pictures.
    let size = unsafe { CMVideoFormatDescriptionGetDimensions(&format.formatDescription()) };
    (size.width as u32, size.height as u32)
}

fn fastest(format: &AVCaptureDeviceFormat) -> f64 {
    // SAFETY: these only read.
    unsafe {
        format
            .videoSupportedFrameRateRanges()
            .iter()
            .map(|range| range.maxFrameRate())
            .fold(0.0, f64::max)
    }
}

/// The smallest pictures that are this large, or else the largest, among those that come fast enough to look smooth.
fn format(camera: &AVCaptureDevice, side: u32) -> Option<Retained<AVCaptureDeviceFormat>> {
    // SAFETY: these only read. Formats of ten bits a color are named "x420", "xf20" and the like.
    let formats: Vec<_> = unsafe { camera.formats() }.iter().collect();
    let is_plain = |format: &AVCaptureDeviceFormat| unsafe {
        let name = format.formatDescription().media_sub_type().to_be_bytes();
        name[0] != b'x'
    };
    let order = |format: &Retained<AVCaptureDeviceFormat>| {
        let (width, height) = size_of(format);
        let is_enough = width.max(height) >= side;
        let area = i64::from(width) * i64::from(height);
        // Of two alike, the slower one makes the better picture.
        let speed = fastest(format) as i64;
        (
            !is_plain(format),
            speed < 24,
            !is_enough,
            if is_enough { area } else { -area },
            speed,
        )
    };
    formats.into_iter().min_by_key(order)
}

pub fn largest(front: bool) -> Option<(u32, u32)> {
    format(&*camera(front)?, u32::MAX).map(|format| size_of(&format))
}

/// The camera, the microphone or both, running until it is dropped.
pub struct Capture {
    session: Retained<AVCaptureSession>,
    pictures: Option<Retained<AVCaptureVideoDataOutput>>,
    camera: Option<Retained<AVCaptureDevice>>,
    taker: Retained<Taker>,
    hears: bool,
}

// SAFETY: a session may be started, stopped and let go of from any thread, one at a time.
unsafe impl Send for Capture {}

impl Capture {
    /// `wanted` picks a camera and how long the longer side of its pictures is. `take` is told whether there is a
    /// microphone.
    pub fn start(
        wanted: Option<(bool, u32)>,
        sound: bool,
        take: impl FnOnce(bool) -> Take,
    ) -> Result<Self> {
        // SAFETY: a session is put together between `beginConfiguration` and `commitConfiguration`, by one thread.
        unsafe {
            let session = AVCaptureSession::new();
            let taker = Taker::alloc().set_ivars(Ivars {
                take: Mutex::new(None),
                clock: session.clone(),
            });
            let taker: Retained<Taker> = msg_send![super(taker), init];
            let queue = DispatchQueue::new("tools.scramble.clips", None);
            let mut capture = Self {
                session,
                pictures: None,
                camera: None,
                taker,
                hears: false,
            };
            capture.session.beginConfiguration();
            let seen = wanted.map(|(front, _)| capture.see(front, &queue));
            if sound {
                capture.hears = capture.hear(&queue).is_some();
            }
            let is_lacking =
                seen.is_some_and(|seen| seen.is_none()) || (wanted.is_none() && !capture.hears);
            // On a Mac the session goes back to a size of its own unless the camera is held until it runs.
            let camera = capture
                .camera
                .clone()
                .filter(|camera| camera.lockForConfiguration().is_ok());
            if let (Some(camera), Some((_, side))) = (&camera, wanted) {
                show(camera, side);
            }
            capture.session.commitConfiguration();
            if !is_lacking {
                let take = take(capture.hears);
                *capture
                    .taker
                    .ivars()
                    .take
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(take);
                capture.session.startRunning();
            }
            if let Some(camera) = camera {
                camera.unlockForConfiguration();
            }
            if capture.session.isRunning() {
                Ok(capture)
            } else {
                Err(Error::Unavailable)
            }
        }
    }

    unsafe fn see(&mut self, front: bool, queue: &DispatchQueue) -> Option<()> {
        let camera = camera(front)?;
        // SAFETY: what can't be added is asked for first.
        unsafe {
            let input = AVCaptureDeviceInput::deviceInputWithDevice_error(&camera).ok()?;
            let output = AVCaptureVideoDataOutput::new();
            output.setVideoSettings(Some(&pixels::wanted(None)));
            output.setAlwaysDiscardsLateVideoFrames(true);
            let taker =
                ProtocolObject::<dyn AVCaptureVideoDataOutputSampleBufferDelegate>::from_ref(
                    &*self.taker,
                );
            output.setSampleBufferDelegate_queue(Some(taker), Some(queue));
            if !self.session.canAddInput(&input) || !self.session.canAddOutput(&output) {
                return None;
            }
            self.session.addInput(&input);
            self.session.addOutput(&output);
            self.pictures = Some(output);
        }
        self.camera = Some(camera);
        self.level();
        Some(())
    }

    unsafe fn hear(&mut self, queue: &DispatchQueue) -> Option<()> {
        // SAFETY: what can't be added is asked for first.
        unsafe {
            let microphone = AVCaptureDevice::defaultDeviceWithMediaType(known(AVMediaTypeAudio))?;
            let input = AVCaptureDeviceInput::deviceInputWithDevice_error(&microphone).ok()?;
            let output = AVCaptureAudioDataOutput::new();
            #[cfg(target_os = "macos")]
            output.setAudioSettings(Some(&super::studio::plain_sound()));
            let taker =
                ProtocolObject::<dyn AVCaptureAudioDataOutputSampleBufferDelegate>::from_ref(
                    &*self.taker,
                );
            output.setSampleBufferDelegate_queue(Some(taker), Some(queue));
            if !self.session.canAddInput(&input) || !self.session.canAddOutput(&output) {
                return None;
            }
            self.session.addInput(&input);
            self.session.addOutput(&output);
        }
        Some(())
    }

    /// A phone's camera lies on its side; its pictures are turned to stand level however the phone is held.
    #[cfg(target_os = "ios")]
    pub fn level(&self) {
        use objc2_av_foundation::AVCaptureDeviceRotationCoordinator;
        let (Some(camera), Some(output)) = (&self.camera, &self.pictures) else {
            return;
        };
        // SAFETY: an angle is set only where the connection can turn by it.
        unsafe {
            let level = AVCaptureDeviceRotationCoordinator::initWithDevice_previewLayer(
                AVCaptureDeviceRotationCoordinator::alloc(),
                camera,
                None,
            );
            let angle = level.videoRotationAngleForHorizonLevelCapture();
            if let Some(link) = output.connectionWithMediaType(known(AVMediaTypeVideo))
                && link.isVideoRotationAngleSupported(angle)
                && link.videoRotationAngle() != angle
            {
                link.setVideoRotationAngle(angle);
            }
        }
    }

    #[cfg(not(target_os = "ios"))]
    pub fn level(&self) {}
}

impl Drop for Capture {
    fn drop(&mut self) {
        // SAFETY: stopping one that doesn't run does nothing.
        unsafe { self.session.stopRunning() };
        #[cfg(target_os = "ios")]
        if self.hears {
            let_others_play();
        }
    }
}

/// The microphone has silenced other apps, which wait to be told that it's over.
#[cfg(target_os = "ios")]
fn let_others_play() {
    use objc2_avf_audio::{AVAudioSession, AVAudioSessionSetActiveOptions};
    // SAFETY: the session is always there.
    let _ = unsafe {
        AVAudioSession::sharedInstance().setActive_withOptions_error(
            false,
            AVAudioSessionSetActiveOptions::NotifyOthersOnDeactivation,
        )
    };
}

/// Picks the camera's pictures. It has to be locked.
unsafe fn show(camera: &AVCaptureDevice, side: u32) {
    let Some(format) = format(camera, side) else {
        return;
    };
    // SAFETY: the format is the camera's own, and the rate one of the format's.
    unsafe {
        camera.setActiveFormat(&format);
        let ranges = format.videoSupportedFrameRateRanges();
        if ranges
            .iter()
            .any(|range| range.minFrameRate() <= 30.0 && range.maxFrameRate() >= 30.0)
        {
            camera.setActiveVideoMinFrameDuration(CMTime::new(1, 30));
        }
    }
}

pub fn shown(buffer: &CVPixelBuffer, side: u32, mirrored: bool) -> Option<crate::Picture> {
    let size = (
        CVPixelBufferGetWidth(buffer) as u32,
        CVPixelBufferGetHeight(buffer) as u32,
    );
    pixels::picture(buffer, fitted(size, side), 0, mirrored)
}

/// The front camera's pictures show what a mirror would.
pub fn run(front: bool, side: u32, frames: &Frames, started: &Sender<Result<()>>) {
    if !may_see() {
        let _ = started.send(Err(Error::Denied));
        return;
    }
    let (given, pictures) = std::sync::mpsc::sync_channel(1);
    let mirrored = mirrors(front);
    let take = move |taken: Taken, _: CMTime| {
        if let Taken::Picture(buffer) = taken
            && let Some(picture) = shown(buffer, side, mirrored)
        {
            let _ = given.try_send(picture);
        }
    };
    let capture = match Capture::start(Some((front, side)), false, |_| Box::new(take)) {
        Ok(capture) => capture,
        Err(problem) => {
            let _ = started.send(Err(problem));
            return;
        }
    };
    let _ = started.send(Ok(()));
    let mut looked = std::time::Instant::now();
    while !frames.has_ended() {
        if let Ok(picture) = pictures.recv_timeout(Duration::from_millis(100)) {
            frames.give(picture);
        }
        if looked.elapsed() > Duration::from_millis(500) {
            capture.level();
            looked = std::time::Instant::now();
        }
    }
}
