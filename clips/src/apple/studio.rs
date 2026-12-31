use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::mpsc::{Receiver, channel, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use objc2::AnyThread;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_av_foundation::{
    AVAsset, AVAssetExportPresetPassthrough, AVAssetExportSession, AVAssetExportSessionStatus,
    AVAssetTrack, AVAssetWriter, AVAssetWriterInput, AVAssetWriterInputPixelBufferAdaptor,
    AVAssetWriterStatus, AVAsynchronousKeyValueLoading, AVFileTypeAppleM4A, AVFileTypeMPEG4,
    AVMediaType, AVMediaTypeAudio, AVMediaTypeVideo, AVMutableComposition, AVURLAsset,
    AVVideoAllowFrameReorderingKey, AVVideoAverageBitRateKey, AVVideoCodecKey,
    AVVideoCodecTypeH264, AVVideoCompressionPropertiesKey, AVVideoHeightKey, AVVideoWidthKey,
};
use objc2_avf_audio::{AVEncoderBitRateKey, AVFormatIDKey, AVNumberOfChannelsKey, AVSampleRateKey};
use objc2_core_foundation::CFRetained;
use objc2_core_media::{
    CMClock, CMSampleBuffer, CMSampleTimingInfo, CMTime, CMTimeRange, kCMTimeZero,
    kCMVideoCodecType_H264,
};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetHeight, CVPixelBufferGetWidth, CVPixelBufferPool,
};
use objc2_foundation::{NSArray, NSString, NSURL};
use objc2_video_toolbox::VTCompressionSession;

use super::capture::{Capture, Taken, may_hear, may_see, mirrors, shown};
use super::{Values, known, number, pixels, values, why};
use crate::{Details, Error, Frames, Picture, Result, Settings, bit_rate, failed};

pub use super::playing::Playing;

const START_WAIT: Duration = Duration::from_secs(15);
const OPEN_WAIT: Duration = Duration::from_secs(20);
const SCALE: i32 = 90_000;
/// How many seconds pictures wait for sound.
const PATIENCE: f64 = 1.0;

fn four(name: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*name)
}

/// AAC with one channel.
fn coded_sound() -> Values {
    // SAFETY: AVFoundation's names never change.
    let names = unsafe {
        [
            AVFormatIDKey,
            AVSampleRateKey,
            AVNumberOfChannelsKey,
            AVEncoderBitRateKey,
        ]
    }
    .map(known);
    let settings = [four(b"aac "), 44_100, 1, 96_000].map(number);
    values(&std::array::from_fn::<(&NSString, &AnyObject), 4, _>(
        |at| (names[at], &settings[at]),
    ))
}

/// A Mac's microphones can have more channels than a file is given.
#[cfg(target_os = "macos")]
pub fn plain_sound() -> Values {
    use objc2_avf_audio::{
        AVLinearPCMBitDepthKey, AVLinearPCMIsBigEndianKey, AVLinearPCMIsFloatKey,
        AVLinearPCMIsNonInterleaved,
    };
    // SAFETY: AVFoundation's names never change.
    let names = unsafe {
        [
            AVFormatIDKey,
            AVSampleRateKey,
            AVNumberOfChannelsKey,
            AVLinearPCMBitDepthKey,
            AVLinearPCMIsFloatKey,
            AVLinearPCMIsBigEndianKey,
            AVLinearPCMIsNonInterleaved,
        ]
    }
    .map(known);
    let settings = [four(b"lpcm"), 44_100, 1, 16, 0, 0, 0].map(number);
    values(&std::array::from_fn::<(&NSString, &AnyObject), 7, _>(
        |at| (names[at], &settings[at]),
    ))
}

fn coded_pictures((width, height): (u32, u32)) -> Values {
    // SAFETY: AVFoundation's names never change.
    unsafe {
        let inside = values(&[
            (
                known(AVVideoAverageBitRateKey),
                &number(bit_rate((width, height))),
            ),
            (known(AVVideoAllowFrameReorderingKey), &number(0)),
        ]);
        values(&[
            (known(AVVideoCodecKey), known(AVVideoCodecTypeH264).as_ref()),
            (known(AVVideoWidthKey), &number(width & !1)),
            (known(AVVideoHeightKey), &number(height & !1)),
            (known(AVVideoCompressionPropertiesKey), &inside),
        ])
    }
}

/// Whether the system has an encoder for videos of this size.
pub fn fits((width, height): (u32, u32)) -> bool {
    let mut made = std::ptr::null_mut();
    // SAFETY: the session is this one's own once it is made.
    unsafe {
        let status = VTCompressionSession::create(
            None,
            (width & !1) as i32,
            (height & !1) as i32,
            kCMVideoCodecType_H264,
            None,
            None,
            None,
            None,
            std::ptr::null_mut(),
            NonNull::from(&mut made),
        );
        let Some(session) = NonNull::new(made).filter(|_| status == 0) else {
            return false;
        };
        let session = CFRetained::from_raw(session);
        let is_ready = session.prepare_to_encode_frames() == 0;
        session.invalidate();
        is_ready
    }
}

fn now() -> CMTime {
    // SAFETY: the clock is always there.
    unsafe { CMClock::host_time_clock().time() }
}

fn since(began: CMTime, time: CMTime) -> f64 {
    // SAFETY: these are plain numbers.
    unsafe { time.subtract(began).seconds() }
}

/// A file as it is written.
struct Writing {
    writer: Retained<AVAssetWriter>,
    pictures: Option<(
        Retained<AVAssetWriterInput>,
        Retained<AVAssetWriterInputPixelBufferAdaptor>,
    )>,
    sound: Option<Retained<AVAssetWriterInput>>,
    began: Option<CMTime>,
    heard: Option<CMTime>,
    longest: f64,
    patience: f64,
}

// SAFETY: a writer may be used from any thread, one at a time.
unsafe impl Send for Writing {}

impl Writing {
    fn new(
        file: &Path,
        size: Option<(u32, u32)>,
        sound: bool,
        longest: Option<Duration>,
    ) -> Result<Self> {
        let _ = std::fs::remove_file(file);
        // SAFETY: settings are of the kinds their names ask for, and an input is asked for before it is added.
        unsafe {
            let kind = known(if size.is_some() {
                AVFileTypeMPEG4
            } else {
                AVFileTypeAppleM4A
            });
            let place = address(file)?;
            let writer = AVAssetWriter::assetWriterWithURL_fileType_error(&place, kind)
                .map_err(|problem| why(Some(&problem), ""))?;
            let add = |kind: Option<&'static AVMediaType>, settings: &Values| {
                let kind = known(kind);
                if !writer.canApplyOutputSettings_forMediaType(Some(settings), kind) {
                    return None;
                }
                let input = AVAssetWriterInput::assetWriterInputWithMediaType_outputSettings(
                    kind,
                    Some(settings),
                );
                input.setExpectsMediaDataInRealTime(true);
                writer.canAddInput(&input).then(|| {
                    writer.addInput(&input);
                    input
                })
            };
            let pictures = match size {
                Some(size) => {
                    let input =
                        add(AVMediaTypeVideo, &coded_pictures(size)).ok_or(Error::Unavailable)?;
                    let filling = AVAssetWriterInputPixelBufferAdaptor::assetWriterInputPixelBufferAdaptorWithAssetWriterInput_sourcePixelBufferAttributes(
                        &input,
                        Some(&pixels::wanted(Some(size))),
                    );
                    Some((input, filling))
                }
                None => None,
            };
            let sound = if sound {
                add(AVMediaTypeAudio, &coded_sound())
            } else {
                None
            };
            if !writer.startWriting() {
                return Err(why(writer.error().as_deref(), "the file cannot be written"));
            }
            let longest = longest.map_or(f64::INFINITY, |longest| longest.as_secs_f64());
            Ok(Self {
                writer,
                pictures,
                sound,
                began: None,
                heard: None,
                longest,
                patience: PATIENCE,
            })
        }
    }

    fn is_full(&self, time: CMTime) -> bool {
        self.began
            .is_some_and(|began| since(began, time) >= self.longest)
    }

    fn problem(&self) -> Error {
        // SAFETY: it only reads.
        why(
            unsafe { self.writer.error() }.as_deref(),
            "the recording was cut short",
        )
    }

    fn begin(&mut self, time: CMTime) {
        if self.began.is_none() {
            // SAFETY: the writer started, and its session starts once.
            unsafe { self.writer.startSessionAtSourceTime(time) };
            self.began = Some(time);
        }
    }

    fn show(&mut self, buffer: &CVPixelBuffer, time: CMTime) -> Result<()> {
        self.begin(time);
        let Some((input, filling)) = &self.pictures else {
            return Ok(());
        };
        // SAFETY: a picture is added only while the writer writes and has room.
        unsafe {
            if self.writer.status() != AVAssetWriterStatus::Writing {
                return Err(self.problem());
            }
            if self.is_full(time) {
                return Ok(());
            }
            if !input.isReadyForMoreMediaData() {
                self.miss_sound(time);
                return Ok(());
            }
            if filling.appendPixelBuffer_withPresentationTime(buffer, time) {
                Ok(())
            } else {
                Err(self.problem())
            }
        }
    }

    /// The writer keeps pictures waiting for a sound that has stopped coming.
    fn miss_sound(&mut self, time: CMTime) {
        let last = self.heard.or(self.began);
        if last.is_some_and(|last| since(last, time) > self.patience)
            && let Some(input) = self.sound.take()
        {
            // SAFETY: the writer writes, and nothing more is added to this input.
            unsafe { input.markAsFinished() };
        }
    }

    fn draw(&mut self, picture: &Picture) -> Result<()> {
        let mut made = std::ptr::null_mut();
        let Some((_, filling)) = &self.pictures else {
            return Ok(());
        };
        // SAFETY: the picture is this one's own once it is made.
        let buffer = unsafe {
            let pool = filling.pixelBufferPool().ok_or_else(|| self.problem())?;
            CVPixelBufferPool::create_pixel_buffer(None, &pool, NonNull::from(&mut made));
            NonNull::new(made).map(|made| CFRetained::from_raw(made))
        };
        let buffer = buffer.filter(|buffer| pixels::copy(picture, buffer));
        self.show(
            &*buffer.ok_or_else(|| failed("there is no room for the picture"))?,
            now(),
        )
    }

    fn hear(&mut self, sample: &CMSampleBuffer, time: CMTime) {
        if self.pictures.is_none() {
            self.begin(time);
        }
        let Some(input) = &self.sound else { return };
        if self.began.is_none() || self.is_full(time) {
            return;
        }
        // SAFETY: a sample is added only while the writer writes and has room.
        unsafe {
            if self.writer.status() == AVAssetWriterStatus::Writing
                && input.isReadyForMoreMediaData()
                && let Some(sample) = at(sample, time)
            {
                input.appendSampleBuffer(&sample);
                self.heard = Some(time);
            }
        }
    }

    fn finish(self, time: CMTime) -> Result<()> {
        // SAFETY: the session ends once, after it began.
        unsafe {
            let Some(began) = self.began else {
                self.writer.cancelWriting();
                return Err(failed("nothing was recorded"));
            };
            if self.writer.status() != AVAssetWriterStatus::Writing {
                return Err(self.problem());
            }
            let length = since(began, time).clamp(0.0, self.longest);
            self.writer
                .endSessionAtSourceTime(began.add(CMTime::with_seconds(length, SCALE)));
            let inputs = [
                self.pictures.as_ref().map(|(input, _)| input),
                self.sound.as_ref(),
            ];
            inputs
                .into_iter()
                .flatten()
                .for_each(|input| input.markAsFinished());
            let (written, writes) = channel();
            let tell = block2::RcBlock::new(move || {
                let _ = written.send(());
            });
            self.writer.finishWritingWithCompletionHandler(&tell);
            let _ = writes.recv();
            if self.writer.status() == AVAssetWriterStatus::Completed {
                Ok(())
            } else {
                Err(self.problem())
            }
        }
    }
}

/// The same sound at a time by the device's clock.
fn at(sample: &CMSampleBuffer, time: CMTime) -> Option<CFRetained<CMSampleBuffer>> {
    // SAFETY: the timing is read and written whole, and the copy is this one's own.
    unsafe {
        let mut timing = std::mem::zeroed::<CMSampleTimingInfo>();
        if sample.sample_timing_info(0, NonNull::from(&mut timing)) != 0 {
            return None;
        }
        timing.presentationTimeStamp = time;
        let mut copy = std::ptr::null_mut();
        CMSampleBuffer::create_copy_with_new_timing(
            None,
            sample,
            1,
            &timing,
            NonNull::from(&mut copy),
        );
        NonNull::new(copy).map(|copy| CFRetained::from_raw(copy))
    }
}

type Shared = Arc<Mutex<Option<Writing>>>;

fn lock(writing: &Shared) -> MutexGuard<'_, Option<Writing>> {
    writing.lock().unwrap_or_else(PoisonError::into_inner)
}

pub struct Recording {
    file: PathBuf,
    writing: Shared,
    capture: Option<Capture>,
    preview: Arc<Frames>,
    size: (u32, u32),
}

impl Recording {
    fn new(file: &Path) -> Self {
        Self {
            file: file.to_path_buf(),
            writing: Arc::default(),
            capture: None,
            preview: Arc::default(),
            size: (0, 0),
        }
    }

    /// Hears what the microphone does into whatever is being written.
    fn hear(&mut self) -> Result<()> {
        let writing = self.writing.clone();
        let take = move |taken: Taken, time: CMTime| {
            if let (Taken::Sound(sample), Some(writing)) = (taken, &mut *lock(&writing)) {
                writing.hear(sample, time);
            }
        };
        self.capture = Some(Capture::start(None, true, |_| Box::new(take))?);
        Ok(())
    }

    pub fn sound(file: &Path, settings: Settings) -> Result<Self> {
        if !may_hear() {
            return Err(Error::Denied);
        }
        let mut recording = Self::new(file);
        recording.preview.end();
        *lock(&recording.writing) = Some(Writing::new(file, None, true, settings.longest)?);
        recording.hear()?;
        Ok(recording)
    }

    pub fn drawn(size: (u32, u32), sound: bool, file: &Path, settings: Settings) -> Result<Self> {
        if sound && !may_hear() {
            return Err(Error::Denied);
        }
        let mut recording = Self::new(file);
        recording.preview.end();
        recording.size = size;
        // Pictures without sound are better than none.
        let hears = sound && recording.hear().is_ok();
        *lock(&recording.writing) = Some(Writing::new(file, Some(size), hears, settings.longest)?);
        Ok(recording)
    }

    pub fn film(front: bool, file: &Path, settings: Settings) -> Result<Self> {
        if !may_see() || !may_hear() {
            return Err(Error::Denied);
        }
        let mut recording = Self::new(file);
        let mirrored = mirrors(front);
        let (started, starts) = sync_channel(1);
        let (writing, preview, file) = (
            recording.writing.clone(),
            recording.preview.clone(),
            file.to_path_buf(),
        );
        let take = move |hears: bool, taken: Taken, time: CMTime| {
            let mut writing = lock(&writing);
            let buffer = match taken {
                Taken::Sound(sample) => {
                    return writing
                        .iter_mut()
                        .for_each(|writing| writing.hear(sample, time));
                }
                Taken::Picture(buffer) => buffer,
            };
            if preview.has_ended() {
                return;
            }
            if writing.is_none() {
                let size = (
                    CVPixelBufferGetWidth(buffer) as u32,
                    CVPixelBufferGetHeight(buffer) as u32,
                );
                let made = Writing::new(&file, Some(size), hears, settings.longest);
                let _ = started.try_send(made.is_ok());
                *writing = made.ok();
            }
            let goes_on = writing.as_mut().is_some_and(|writing| {
                writing.show(buffer, time).is_ok() && !writing.is_full(time)
            });
            drop(writing);
            // The one who films themselves sees what a mirror would show; the video has it as others see it.
            match shown(buffer, settings.side, mirrored) {
                Some(picture) if goes_on => preview.give(picture),
                _ => preview.end(),
            }
        };
        recording.capture = Some(Capture::start(
            Some((front, settings.side)),
            true,
            |hears| Box::new(move |taken, time| take(hears, taken, time)),
        )?);
        if starts.recv_timeout(START_WAIT) == Ok(true) {
            Ok(recording)
        } else {
            Err(Error::Unavailable)
        }
    }

    pub fn add(&mut self, picture: Picture) -> Result<()> {
        if (picture.width, picture.height) != self.size {
            return Err(failed("the picture has another size"));
        }
        lock(&self.writing)
            .as_mut()
            .map_or(Ok(()), |writing| writing.draw(&picture))
    }

    pub fn pictures(&self) -> Arc<Frames> {
        self.preview.clone()
    }

    pub fn finish(mut self) -> Result<()> {
        let time = now();
        self.preview.end();
        self.capture = None;
        let writing = lock(&self.writing).take();
        let result = writing.map_or_else(
            || Err(failed("nothing was recorded")),
            |writing| writing.finish(time),
        );
        if result.is_ok() {
            self.file = PathBuf::new();
        }
        result
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.preview.end();
        self.capture = None;
        if let Some(writing) = lock(&self.writing).take() {
            // SAFETY: the writer is let go of right after.
            unsafe { writing.writer.cancelWriting() };
        }
        if !self.file.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.file);
        }
    }
}

fn address(file: &Path) -> Result<Retained<NSURL>> {
    let file = file
        .to_str()
        .ok_or_else(|| failed("a file's name can't be used"))?;
    Ok(NSURL::fileURLWithPath(&NSString::from_str(file)))
}

/// A clip read far enough to say what it holds.
pub struct Held {
    pub asset: Retained<AVURLAsset>,
    pub pictures: Option<Retained<AVAssetTrack>>,
    pub sound: Option<Retained<AVAssetTrack>>,
}

#[allow(deprecated)]
pub fn look(clip: &str) -> Result<Held> {
    let place = if clip.starts_with("https://") {
        NSURL::URLWithString(&NSString::from_str(clip))
            .ok_or_else(|| failed("that is not an address"))?
    } else {
        address(Path::new(clip))?
    };
    // SAFETY: what is read has been loaded by then, and the block may be called from any thread.
    unsafe {
        let asset = AVURLAsset::URLAssetWithURL_options(&place, None);
        let keys = ["playable", "duration", "tracks"].map(NSString::from_str);
        let (loaded, loads): (_, Receiver<()>) = channel();
        let tell = block2::RcBlock::new(move || {
            let _ = loaded.send(());
        });
        asset.loadValuesAsynchronouslyForKeys_completionHandler(
            &NSArray::from_retained_slice(&keys),
            Some(&tell),
        );
        // An address has to be reached first.
        if loads.recv_timeout(OPEN_WAIT).is_err() {
            asset.cancelLoading();
            return Err(failed("it took too long to open"));
        }
        let first = |kind| asset.tracksWithMediaType(known(kind)).firstObject();
        let (pictures, sound) = (first(AVMediaTypeVideo), first(AVMediaTypeAudio));
        if !asset.isPlayable() || (pictures.is_none() && sound.is_none()) {
            return Err(failed("that is not sound or video that can be played"));
        }
        Ok(Held {
            asset,
            pictures,
            sound,
        })
    }
}

pub fn details(clip: &str) -> Result<Details> {
    let held = look(clip)?;
    // SAFETY: it has been loaded.
    let seconds = unsafe { held.asset.duration().seconds() };
    Ok(Details {
        seconds: if seconds.is_finite() {
            seconds as f32
        } else {
            0.0
        },
        bytes: std::fs::metadata(clip).map_or(0, |file| file.len()),
        has_pictures: held.pictures.is_some(),
    })
}

#[allow(deprecated)]
pub fn join(clips: &[&Path], into: &Path) -> Result<()> {
    let held = clips
        .iter()
        .map(|clip| look(&clip.to_string_lossy()))
        .collect::<Result<Vec<_>>>()?;
    // SAFETY: every track has been loaded.
    unsafe {
        let size = |held: &Held| {
            held.pictures
                .as_ref()
                .map(|track| (track.naturalSize().width, track.naturalSize().height))
        };
        let is_alike = |clip: &Held| {
            size(clip).is_some()
                && size(clip) == size(&held[0])
                && clip.sound.is_some() == held[0].sound.is_some()
        };
        if !held.iter().all(is_alike) {
            return Err(Error::Different);
        }
        let whole = AVMutableComposition::composition();
        let track = |kind| {
            let track = whole.addMutableTrackWithMediaType_preferredTrackID(known(kind), 0);
            track.ok_or_else(|| failed("the clips could not be joined"))
        };
        let seen = track(AVMediaTypeVideo)?;
        let heard = held[0]
            .sound
            .is_some()
            .then(|| track(AVMediaTypeAudio))
            .transpose()?;
        let mut end = kCMTimeZero;
        for clip in &held {
            let Some(pictures) = &clip.pictures else {
                continue;
            };
            let range = pictures.timeRange();
            seen.insertTimeRange_ofTrack_atTime_error(range, pictures, end)
                .map_err(|problem| why(Some(&problem), ""))?;
            if let (Some(heard), Some(sound)) = (&heard, &clip.sound) {
                let there = sound.timeRange();
                let length = there.duration.minimum(range.duration);
                heard
                    .insertTimeRange_ofTrack_atTime_error(
                        CMTimeRange::new(there.start, length),
                        sound,
                        end,
                    )
                    .map_err(|problem| why(Some(&problem), ""))?;
            }
            end = end.add(range.duration);
        }
        let export = AVAssetExportSession::initWithAsset_presetName(
            AVAssetExportSession::alloc(),
            AsRef::<AVAsset>::as_ref(&*whole),
            AVAssetExportPresetPassthrough,
        )
        .ok_or_else(|| failed("the clips could not be joined"))?;
        let _ = std::fs::remove_file(into);
        let place = address(into)?;
        export.setOutputURL(Some(&place));
        export.setOutputFileType(AVFileTypeMPEG4);
        let (written, writes) = channel();
        let tell = block2::RcBlock::new(move || {
            let _ = written.send(());
        });
        export.exportAsynchronouslyWithCompletionHandler(&tell);
        let _ = writes.recv();
        if export.status() == AVAssetExportSessionStatus::Completed {
            Ok(())
        } else {
            Err(why(
                export.error().as_deref(),
                "the clips could not be written",
            ))
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn a_silent_microphone_holds_no_pictures_back() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut noise = || {
            let mut pixels = Vec::with_capacity(1280 * 720 * 4);
            while pixels.len() < 1280 * 720 * 4 {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                pixels.extend_from_slice(&state.to_le_bytes());
            }
            Picture {
                width: 1280,
                height: 720,
                pixels,
            }
        };
        let pictures: Vec<Picture> = (0..6).map(|_| noise()).collect();
        for (sound, patience) in [(false, 1.0), (true, f64::INFINITY), (true, 1.0)] {
            let file = std::env::temp_dir().join("silent.mp4");
            let mut writing = Writing::new(&file, Some((1280, 720)), sound, None).unwrap();
            writing.patience = patience;
            let mut refused = Vec::new();
            let began = std::time::Instant::now();
            for number in 0..450 {
                let (input, _) = writing.pictures.as_ref().unwrap();
                // SAFETY: it only reads.
                if !unsafe { input.isReadyForMoreMediaData() } {
                    refused.push(number);
                }
                writing.draw(&pictures[number % 6]).unwrap();
                let next = Duration::from_millis(33) * (number as u32 + 1);
                std::thread::sleep(next.saturating_sub(began.elapsed()));
            }
            let took = began.elapsed();
            let has_sound = writing.sound.is_some();
            let done = writing.finish(now());
            let details = details(&file.to_string_lossy());
            println!(
                "sound {sound}, patience {patience}, sound left {has_sound}, took {took:?}, refused {} {refused:?}, {done:?}, {details:?}",
                refused.len()
            );
        }
    }
}
