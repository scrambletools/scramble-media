use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ndk::audio::{AudioDirection, AudioFormat, AudioStream, AudioStreamBuilder};
use ndk::media::media_codec::{
    DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodec, MediaCodecDirection,
};
use ndk::media::media_format::MediaFormat;

use super::film::{Film, SECOND, Sample};
use super::gl::Drawing;
use super::java;
use crate::{Camera, Error, Frames, Picture, Result, Settings, bit_rate, failed};

pub use super::film::join;
pub use super::playing::Playing;

const H264: &str = "video/avc";
const AAC: &str = "audio/mp4a-latm";
const RATE: i32 = 48_000;
const CONFIG: u32 = 2;
const END: u32 = 4;
const FINISH_WAIT: Duration = Duration::from_secs(10);

pub fn details(clip: &str) -> Result<crate::Details> {
    super::film::look(clip).map(|(details, _)| details)
}

/// Encoders take even sizes alone.
fn even((width, height): (u32, u32)) -> (i32, i32) {
    ((width & !1) as i32, (height & !1) as i32)
}

pub fn fits(size: (u32, u32)) -> bool {
    java::encoder_takes(H264, even(size))
}

/// Says when things happen, in millionths of a second.
#[derive(Clone, Copy)]
struct Clock(Instant);

impl Clock {
    fn now(self) -> i64 {
        i64::try_from(self.0.elapsed().as_micros()).unwrap_or(i64::MAX)
    }
}

/// What the threads of a recording share.
#[derive(Clone)]
struct Shared {
    film: Arc<Mutex<Option<Film>>>,
    clock: Clock,
    has_ended: Arc<AtomicBool>,
}

impl Shared {
    fn film(&self) -> MutexGuard<'_, Option<Film>> {
        self.film.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn with<T>(&self, run: impl FnOnce(&mut Film) -> T) -> Option<T> {
        self.film().as_mut().map(run)
    }

    fn is_over(&self) -> bool {
        self.has_ended.load(Ordering::Relaxed) || self.is_full()
    }

    fn is_full(&self) -> bool {
        self.with(|film| film.is_full(self.clock.now()))
            .unwrap_or(true)
    }

    /// Hands on what the codec has made, waiting so long for more. True once the codec said that it has ended.
    fn pass_on(&self, codec: &MediaCodec, pictures: bool, wait: Duration) -> Result<bool> {
        loop {
            match codec.dequeue_output_buffer(wait).map_err(failed)? {
                DequeuedOutputBufferInfoResult::TryAgainLater => return Ok(false),
                DequeuedOutputBufferInfoResult::OutputBuffersChanged => {}
                DequeuedOutputBufferInfoResult::OutputFormatChanged => {
                    let format = codec.output_format();
                    self.with(|film| film.format(pictures, format));
                }
                DequeuedOutputBufferInfoResult::Buffer(buffer) => {
                    let (info, room) = (*buffer.info(), buffer.buffer());
                    let from = usize::try_from(info.offset()).unwrap_or(0);
                    let bytes = room.get(from..from + usize::try_from(info.size()).unwrap_or(0));
                    let sample = Sample {
                        bytes: bytes.unwrap_or_default().to_vec(),
                        time: info.presentation_time_us(),
                        flags: info.flags() & !END,
                    };
                    codec.release_output_buffer(buffer, false).map_err(failed)?;
                    if !sample.bytes.is_empty() && info.flags() & CONFIG == 0 {
                        self.with(|film| film.write(pictures, sample)).transpose()?;
                    }
                    if info.flags() & END != 0 {
                        return Ok(true);
                    }
                }
            }
        }
    }

    fn pass_on_rest(&self, codec: &MediaCodec, pictures: bool) -> Result<()> {
        let began = Instant::now();
        while !self.pass_on(codec, pictures, Duration::from_millis(10))? {
            if began.elapsed() > FINISH_WAIT {
                return Err(failed("the encoder did not end"));
            }
        }
        Ok(())
    }
}

fn encoder(kind: &str, format: &MediaFormat) -> Option<MediaCodec> {
    let codec = MediaCodec::from_encoder_type(kind)?;
    codec
        .configure(format, None, MediaCodecDirection::Encoder)
        .ok()?;
    Some(codec)
}

struct Microphone {
    stream: AudioStream,
    codec: MediaCodec,
}

impl Microphone {
    fn open() -> Option<Self> {
        let stream = AudioStreamBuilder::new()
            .ok()?
            .direction(AudioDirection::Input)
            .channel_count(1)
            .sample_rate(RATE)
            .format(AudioFormat::PCM_I16)
            .open_stream()
            .ok()?;
        let mut format = MediaFormat::new();
        format.set_str("mime", AAC);
        format.set_i32("sample-rate", stream.sample_rate());
        format.set_i32("channel-count", 1);
        format.set_i32("bitrate", 96_000);
        format.set_i32("aac-profile", 2);
        let codec = encoder(AAC, &format)?;
        codec.start().ok()?;
        stream.request_start().ok()?;
        Some(Self { stream, codec })
    }

    /// Codes what is heard until the recording is over.
    fn record(&self, shared: &Shared) -> Result<()> {
        let rate = i64::from(self.stream.sample_rate());
        let mut heard = [0i16; 1024];
        let (mut began, mut samples) = (None, 0);
        while !shared.is_over() {
            // SAFETY: there is room for as many samples as are asked for.
            let read = unsafe {
                self.stream
                    .read(heard.as_mut_ptr().cast(), heard.len() as i32, 100_000_000)
            };
            let read = read.map_err(failed)?;
            if read == 0 {
                continue;
            }
            let began =
                *began.get_or_insert_with(|| shared.clock.now() - i64::from(read) * SECOND / rate);
            let mut rest = &heard[..read as usize];
            while !rest.is_empty() && !shared.is_over() {
                let count = self
                    .feed(rest, began + samples * SECOND / rate, 0)?
                    .unwrap_or(0);
                rest = &rest[count..];
                samples += count as i64;
                shared.pass_on(&self.codec, false, Duration::ZERO)?;
            }
        }
        let _ = self.stream.request_stop();
        let (end, asked) = (began.unwrap_or(0) + samples * SECOND / rate, Instant::now());
        while self.feed(&[], end, END)?.is_none() && asked.elapsed() < FINISH_WAIT {
            shared.pass_on(&self.codec, false, Duration::ZERO)?;
        }
        shared.pass_on_rest(&self.codec, false)
    }

    /// Gives the encoder as many samples as it has room for, unless it has no buffer free.
    fn feed(&self, samples: &[i16], time: i64, flags: u32) -> Result<Option<usize>> {
        let wait = Duration::from_millis(20);
        let free = self.codec.dequeue_input_buffer(wait).map_err(failed)?;
        let DequeuedInputBufferResult::Buffer(mut buffer) = free else {
            return Ok(None);
        };
        let room = buffer.buffer_mut();
        let count = samples.len().min(room.len() / 2);
        for (sample, bytes) in samples.iter().zip(room.as_chunks_mut::<2>().0) {
            let [low, high] = sample.to_ne_bytes();
            bytes[0].write(low);
            bytes[1].write(high);
        }
        self.codec
            .queue_input_buffer(buffer, 0, count * 2, time as u64, flags)
            .map_err(failed)?;
        Ok(Some(count))
    }
}

struct Given {
    picture: Picture,
    mirrored: bool,
    time: i64,
}

fn picture_encoder((width, height): (i32, i32)) -> Option<(MediaCodec, Drawing)> {
    let mut format = MediaFormat::new();
    format.set_str("mime", H264);
    for (name, value) in [
        ("width", width),
        ("height", height),
        // COLOR_FormatSurface
        ("color-format", 0x7f00_0789),
        ("bitrate", bit_rate((width as u32, height as u32)) as i32),
        ("frame-rate", 30),
        ("i-frame-interval", 1),
        // BT.709, limited range, as other videos have.
        ("color-standard", 1),
        ("color-range", 2),
        ("color-transfer", 3),
    ] {
        format.set_i32(name, value);
    }
    let codec = encoder(H264, &format)?;
    let window = codec.create_input_surface().ok()?;
    codec.start().ok()?;
    let drawing = Drawing::onto(&window, (width, height))?;
    Some((codec, drawing))
}

/// Codes the pictures given until nobody can give more.
fn draw(
    size: (i32, i32),
    given: &Receiver<Given>,
    shared: &Shared,
    started: &Sender<bool>,
) -> Result<()> {
    let Some((codec, drawing)) = picture_encoder(size) else {
        let _ = started.send(false);
        return Err(Error::Unavailable);
    };
    let _ = started.send(true);
    for Given {
        picture,
        mirrored,
        time,
    } in given
    {
        shared.with(|film| film.begin(time));
        if shared.is_full() {
            continue;
        }
        if !drawing.show(&picture, mirrored, time * 1000) {
            return Err(failed("a picture could not be written"));
        }
        shared.pass_on(&codec, true, Duration::ZERO)?;
    }
    codec.set_signal_end_of_input_stream().map_err(failed)?;
    shared.pass_on_rest(&codec, true)
}

pub struct Recording {
    file: PathBuf,
    shared: Shared,
    preview: Arc<Frames>,
    size: (u32, u32),
    given: Option<SyncSender<Given>>,
    filming: Option<JoinHandle<()>>,
    drawing: Option<JoinHandle<Result<()>>>,
    hearing: Option<JoinHandle<Result<()>>>,
}

impl Recording {
    fn new(file: &Path, pictures: bool, sound: bool, longest: Option<Duration>) -> Result<Self> {
        if sound && !java::allowed("RECORD_AUDIO") {
            return Err(Error::Denied);
        }
        let longest = longest
            .and_then(|longest| i64::try_from(longest.as_micros()).ok())
            .unwrap_or(i64::MAX);
        let film = Film::new(file, pictures, sound, longest)?;
        Ok(Self {
            file: file.to_path_buf(),
            shared: Shared {
                film: Arc::new(Mutex::new(Some(film))),
                clock: Clock(Instant::now()),
                has_ended: Arc::default(),
            },
            preview: Arc::default(),
            size: (0, 0),
            given: None,
            filming: None,
            drawing: None,
            hearing: None,
        })
    }

    pub fn sound(file: &Path, settings: Settings) -> Result<Self> {
        let mut recording = Self::new(file, false, true, settings.longest)?;
        recording.preview.end();
        if recording.hear() {
            Ok(recording)
        } else {
            Err(Error::Unavailable)
        }
    }

    pub fn film(front: bool, file: &Path, settings: Settings) -> Result<Self> {
        let mut recording = Self::new(file, true, true, settings.longest)?;
        let camera = Camera::default();
        camera.start(front, settings.side)?;
        recording.hear_if_possible();
        let first = (0..5)
            .find_map(|_| camera.picture())
            .ok_or(Error::Unavailable)?;
        recording.draw((first.width, first.height))?;
        let given = recording.given.take().ok_or(Error::Unavailable)?;
        let (shared, preview) = (recording.shared.clone(), recording.preview.clone());
        recording.filming = Some(std::thread::spawn(move || {
            let mut picture = Some(first);
            while !preview.has_ended() && !shared.is_full() {
                if let Some(picture) = picture {
                    let time = shared.clock.now();
                    // The front camera's pictures are as in a mirror, which only the person filmed wants to see.
                    if given
                        .send(Given {
                            picture: picture.clone(),
                            mirrored: front,
                            time,
                        })
                        .is_err()
                    {
                        break;
                    }
                    preview.give(picture);
                }
                picture = camera.picture();
            }
            preview.end();
        }));
        Ok(recording)
    }

    pub fn drawn(size: (u32, u32), sound: bool, file: &Path, settings: Settings) -> Result<Self> {
        let mut recording = Self::new(file, true, sound, settings.longest)?;
        recording.preview.end();
        recording.size = size;
        if sound {
            recording.hear_if_possible();
        }
        recording.draw(size)?;
        Ok(recording)
    }

    fn draw(&mut self, size: (u32, u32)) -> Result<()> {
        let (given, waiting) = sync_channel(2);
        let (started, starts) = channel();
        let shared = self.shared.clone();
        self.drawing = Some(std::thread::spawn(move || {
            draw(even(size), &waiting, &shared, &started)
        }));
        self.given = Some(given);
        if starts.recv() == Ok(true) {
            Ok(())
        } else {
            Err(Error::Unavailable)
        }
    }

    fn hear(&mut self) -> bool {
        let (started, starts) = channel();
        let shared = self.shared.clone();
        self.hearing = Some(std::thread::spawn(move || {
            let microphone = Microphone::open();
            let _ = started.send(microphone.is_some());
            microphone.map_or(Ok(()), |microphone| microphone.record(&shared))
        }));
        starts.recv() == Ok(true)
    }

    /// Pictures without sound are better than none.
    fn hear_if_possible(&mut self) {
        if !self.hear() {
            self.shared.with(Film::without_sound);
        }
    }

    pub fn add(&mut self, picture: Picture) -> Result<()> {
        let given = self
            .given
            .as_ref()
            .ok_or_else(|| failed("no pictures are asked for"))?;
        if (picture.width, picture.height) != self.size {
            return Err(failed("the picture has another size"));
        }
        let time = self.shared.clock.now();
        given
            .send(Given {
                picture,
                mirrored: false,
                time,
            })
            .map_err(|_| failed("the picture could not be written"))
    }

    pub fn pictures(&self) -> Arc<Frames> {
        self.preview.clone()
    }

    /// Ends every thread. The film is the last one's to finish.
    fn end(&mut self) -> Result<()> {
        self.preview.end();
        self.shared.has_ended.store(true, Ordering::Relaxed);
        if let Some(filming) = self.filming.take() {
            let _ = filming.join();
        }
        self.given = None;
        let threads = [self.drawing.take(), self.hearing.take()];
        threads.into_iter().flatten().try_for_each(|thread| {
            thread
                .join()
                .unwrap_or_else(|_| Err(failed("the recording did not end")))
        })
    }

    pub fn finish(mut self) -> Result<()> {
        let time = self.shared.clock.now();
        self.end()?;
        let film = self.shared.film().take();
        let result = film.map_or_else(
            || Err(failed("nothing was recorded")),
            |film| film.finish(time),
        );
        if result.is_ok() {
            self.file = PathBuf::new();
        }
        result
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        let _ = self.end();
        if !self.file.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.file);
        }
    }
}
