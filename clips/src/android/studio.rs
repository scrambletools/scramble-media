use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ndk::media::media_codec::{
    DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodec, MediaCodecDirection,
};
use ndk::media::media_format::MediaFormat;

use super::camera::{Feed, Placed};
use super::film::{Film, SECOND, Sample};
use super::gl::{Drawing, Screen, UPRIGHT};
use super::java;
use super::sound::Stream;
use crate::frames::turned;
use crate::{Error, Frames, Picture, Result, Settings, bit_rate, failed, fitted};

pub use super::film::join;
pub use super::playing::Playing;

const H264: &str = "video/avc";
const AAC: &str = "audio/mp4a-latm";
const RATE: i32 = 48_000;
const REOPEN_WAIT: Duration = Duration::from_millis(50);
/// The camera may stall once before it gives its first picture.
const START_WAIT: Duration = Duration::from_secs(8);
const CONFIG: u32 = 2;
const END: u32 = 4;
const FRAME: i64 = SECOND / 30;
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
    ended: Arc<OnceLock<i64>>,
}

impl Shared {
    fn film(&self) -> MutexGuard<'_, Option<Film>> {
        self.film.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn with<T>(&self, run: impl FnOnce(&mut Film) -> T) -> Option<T> {
        self.film().as_mut().map(run)
    }

    /// Ends the recording unless it has ended, and says when it did.
    fn end(&self) -> i64 {
        *self.ended.get_or_init(|| self.clock.now())
    }

    fn is_over(&self) -> bool {
        self.ended.get().is_some() || self.is_full()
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

/// How long so many samples are.
fn length(samples: i64) -> i64 {
    samples * SECOND / i64::from(RATE)
}

struct Microphone<'a> {
    stream: Option<Stream>,
    codec: MediaCodec,
    shared: &'a Shared,
    began: Option<i64>,
    samples: i64,
}

impl<'a> Microphone<'a> {
    fn open(shared: &'a Shared) -> Option<Self> {
        let mut format = MediaFormat::new();
        format.set_str("mime", AAC);
        format.set_i32("sample-rate", RATE);
        format.set_i32("channel-count", 1);
        format.set_i32("bitrate", 96_000);
        format.set_i32("aac-profile", 2);
        let codec = encoder(AAC, &format)?;
        codec.start().ok()?;
        Some(Self {
            stream: Some(Stream::open(RATE)?),
            codec,
            shared,
            began: None,
            samples: 0,
        })
    }

    /// When the next sample would be heard.
    fn time(&self) -> i64 {
        self.began.unwrap_or(0) + length(self.samples)
    }

    /// Codes what is heard until the recording is over.
    fn record(mut self) -> Result<()> {
        let mut heard = [0; 1024];
        let mut was_lost = false;
        while !self.shared.is_over() {
            let read = self.stream.as_ref().map(|stream| stream.read(&mut heard));
            let Some(Some(count)) = read else {
                self.stream = None;
                std::thread::sleep(REOPEN_WAIT);
                self.stream = Stream::open(RATE);
                was_lost = true;
                continue;
            };
            if count == 0 {
                continue;
            }
            let time = self.shared.clock.now() - length(count as i64);
            self.began.get_or_insert(time);
            if std::mem::take(&mut was_lost) {
                while !self.shared.is_over() && self.time() + length(1024) <= time {
                    self.code(&[0; 1024])?;
                }
            }
            self.code(&heard[..count])?;
        }
        self.stream = None;
        let (end, asked) = (self.time(), Instant::now());
        while self.feed(&[], end, END)?.is_none() && asked.elapsed() < FINISH_WAIT {
            self.shared.pass_on(&self.codec, false, Duration::ZERO)?;
        }
        self.shared.pass_on_rest(&self.codec, false)
    }

    fn code(&mut self, mut samples: &[i16]) -> Result<()> {
        while !samples.is_empty() && !self.shared.is_over() {
            let count = self.feed(samples, self.time(), 0)?.unwrap_or(0);
            samples = &samples[count..];
            self.samples += count as i64;
            self.shared.pass_on(&self.codec, false, Duration::ZERO)?;
        }
        Ok(())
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
    time: i64,
}

/// The encoder of pictures, and what draws them onto its window.
struct Painter<'a> {
    drawing: Drawing,
    codec: MediaCodec,
    shared: &'a Shared,
    last: Option<([f32; 16], (u32, u32), i64)>,
}

impl<'a> Painter<'a> {
    /// `preview` asks for a drawing of the camera's pictures, which can then be read up to this side.
    fn new((width, height): (i32, i32), preview: Option<i32>, shared: &'a Shared) -> Option<Self> {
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
        Some(Self {
            drawing: Drawing::onto(&window, (width, height), preview)?,
            codec,
            shared,
            last: None,
        })
    }

    /// Codes what is in the drawing's texture.
    fn show(&mut self, placing: [f32; 16], shape: (u32, u32), time: i64) -> Result<()> {
        if !self.drawing.show(&placing, shape, time * 1000) {
            return Err(failed("a picture could not be written"));
        }
        self.last = Some((placing, shape, time));
        self.shared.pass_on(&self.codec, true, Duration::ZERO)?;
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        // Android 9 shows the last picture only for as long as the one before, so it comes again at the end.
        if let Some((placing, shape, last)) = self.last {
            let end = self.shared.end();
            let end = self.shared.with(|film| film.end(end)).unwrap_or(end);
            for time in [end - 2 * FRAME, end - FRAME] {
                if time > last {
                    self.show(placing, shape, time)?;
                }
            }
        }
        self.codec
            .set_signal_end_of_input_stream()
            .map_err(failed)?;
        self.shared.pass_on_rest(&self.codec, true)
    }
}

/// Codes the camera's pictures straight from the graphics chip until the recording is over.
fn film(
    front: bool,
    side: u32,
    shared: &Shared,
    preview: &Frames,
    started: Sender<()>,
) -> Result<()> {
    let camera = Placed::find(front)?;
    let (width, height) = camera.video_size(side).ok_or(Error::Unavailable)?;
    let upright = |quarters: u8| match quarters % 2 {
        0 => (width as u32, height as u32),
        _ => (height as u32, width as u32),
    };
    let size = even(upright(camera.quarters(camera.screen())));
    let mut painter = Painter::new(size, Some(side as i32), shared).ok_or(Error::Unavailable)?;
    let mut screen =
        Screen::new(painter.drawing.texture, (width, height)).ok_or(Error::Unavailable)?;
    let mut feed = Feed::open(camera, screen.window().ok_or(Error::Unavailable)?)?;
    let (asked, mut started) = (Instant::now(), Some(started));
    let mut came = false;
    while feed.goes_on(came) && !shared.is_over() {
        let next = screen.next();
        came = next.is_some();
        let Some(placing) = next else {
            if started.is_some() && asked.elapsed() > START_WAIT {
                return Err(Error::Unavailable);
            }
            std::thread::sleep(Duration::from_millis(4));
            continue;
        };
        let time = shared.clock.now();
        shared.with(|film| film.begin(time));
        if let Some(started) = started.take() {
            let _ = started.send(());
        }
        let shape = upright(feed.camera.quarters(feed.screen));
        preview.give(
            painter
                .drawing
                .read(&turned(&placing, feed.screen, false), fitted(shape, side)),
        );
        // The front camera's pictures are as in a mirror, which only the person filmed wants to see.
        let placing = turned(&placing, feed.screen, feed.camera.is_front());
        painter.show(placing, shape, time)?;
    }
    drop(feed);
    painter.finish()
}

/// Codes the pictures given until nobody can give more.
fn draw(
    size: (i32, i32),
    given: &Receiver<Given>,
    shared: &Shared,
    started: &Sender<bool>,
) -> Result<()> {
    let Some(mut painter) = Painter::new(size, None, shared) else {
        let _ = started.send(false);
        return Err(Error::Unavailable);
    };
    let _ = started.send(true);
    for Given { picture, time } in given {
        shared.with(|film| film.begin(time));
        if shared.is_full() {
            continue;
        }
        if !painter.drawing.fill(&picture) {
            return Err(failed("a picture could not be written"));
        }
        painter.show(UPRIGHT, (picture.width, picture.height), time)?;
    }
    painter.finish()
}

pub struct Recording {
    file: PathBuf,
    shared: Shared,
    preview: Arc<Frames>,
    size: (u32, u32),
    given: Option<SyncSender<Given>>,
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
                ended: Arc::default(),
            },
            preview: Arc::default(),
            size: (0, 0),
            given: None,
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
        if !java::allowed("CAMERA") {
            return Err(Error::Denied);
        }
        let mut recording = Self::new(file, true, true, settings.longest)?;
        recording.hear_if_possible();
        let (started, starts) = channel();
        let (shared, preview) = (recording.shared.clone(), recording.preview.clone());
        recording.drawing = Some(std::thread::spawn(move || {
            let result = film(front, settings.side, &shared, &preview, started);
            preview.end();
            shared.end();
            result
        }));
        if starts.recv().is_err() {
            recording.join()?;
            return Err(Error::Unavailable);
        }
        Ok(recording)
    }

    pub fn drawn(size: (u32, u32), sound: bool, file: &Path, settings: Settings) -> Result<Self> {
        if !fits(size) {
            return Err(Error::Unavailable);
        }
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
            let result = draw(even(size), &waiting, &shared, &started);
            if result.is_err() {
                shared.end();
            }
            result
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
            let microphone = Microphone::open(&shared);
            let _ = started.send(microphone.is_some());
            microphone.map_or(Ok(()), Microphone::record)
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
            .send(Given { picture, time })
            .map_err(|_| failed("the picture could not be written"))
    }

    pub fn pictures(&self) -> Arc<Frames> {
        self.preview.clone()
    }

    /// Ends every thread, and says the first problem any of them had.
    fn join(&mut self) -> Result<()> {
        self.preview.end();
        self.shared.end();
        self.given = None;
        let ended = [self.drawing.take(), self.hearing.take()].map(|thread| {
            thread.map_or(Ok(()), |thread| {
                thread
                    .join()
                    .unwrap_or_else(|_| Err(failed("the recording did not end")))
            })
        });
        ended.into_iter().collect()
    }

    pub fn finish(mut self) -> Result<()> {
        let time = self.shared.end();
        let ended = self.join();
        let film = self.shared.film().take();
        let written = film.map_or_else(
            || Err(failed("nothing was recorded")),
            |film| film.finish(time),
        );
        if written.is_err() {
            return ended.and(written);
        }
        // What was written before a problem is worth keeping.
        self.file = PathBuf::new();
        Ok(())
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        let _ = self.join();
        if !self.file.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.file);
        }
    }
}
