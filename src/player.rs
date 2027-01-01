//! Playing a file or stream: a reading thread that hands packets to a
//! thread per decoder, sound through the audio output, and pictures for
//! the interface to draw when the clock reaches them.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ffmpeg_next as ffmpeg;

use crate::audio;
use crate::clock::Clock;
use crate::decode::{self, Picture};
use crate::edit::{Edit, OWN, Span};
use crate::frame::{self, VideoFrame};
use crate::info::MediaInfo;
use crate::inputs::{self, Inputs, SOUND_TRACKS};
use crate::lanes::Mixed;
use crate::queue::{Item, PacketQueue};
use crate::subtitle::{self, Cue, Cues, PictureCues, SubtitlePicture};
use crate::web::{Entry, Page};

/// What to open: a file, an address FFmpeg reads, such as an HTTP or
/// RTSP stream, or sound arriving live from elsewhere in the program, as
/// a network stream plaa listens to, by its own id and name, its sound
/// from [`Options::live`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Source {
    File(PathBuf),
    Url(String),
    Live { id: String, name: String },
}

impl Source {
    /// A command line argument or dropped text: an address when it has a
    /// scheme FFmpeg reads, else a file.
    pub fn parse(text: &str) -> Self {
        let looks_like_url = text.split_once("://").is_some_and(|(scheme, _)| {
            !scheme.is_empty()
                && scheme
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || "+-.".contains(character))
        });
        if looks_like_url && !text.starts_with("file://") {
            Source::Url(text.to_owned())
        } else {
            let path = text.strip_prefix("file://").unwrap_or(text);
            Source::File(PathBuf::from(path))
        }
    }

    /// The name to show: the file's name, or the address.
    pub fn name(&self) -> String {
        #[cfg(target_os = "android")]
        if let Source::File(path) = self
            && let Some(name) = crate::android::name(path)
        {
            return name;
        }
        match self {
            Source::File(path) => path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string()),
            Source::Url(url) => url.clone(),
            Source::Live { name, .. } => name.clone(),
        }
    }

    pub(crate) fn path(&self) -> &Path {
        match self {
            Source::File(path) => path,
            Source::Url(url) => Path::new(url),
            Source::Live { id, .. } => Path::new(id),
        }
    }

    pub fn is_url(&self) -> bool {
        matches!(self, Source::Url(_))
    }

    pub fn is_live(&self) -> bool {
        matches!(self, Source::Live { .. })
    }
}

/// Where a live source's sound comes from: given the output's rate, a
/// pull that fills two interleaved channels at that rate with what came,
/// taken a chunk at a time as a sound device takes it.
#[derive(Clone)]
pub struct LiveSound(pub Arc<dyn Fn(u32) -> LivePull + Send + Sync>);

/// Fills its slice with the next frames, silence where none came.
pub type LivePull = Box<dyn FnMut(&mut [f32]) + Send>;

impl std::fmt::Debug for LiveSound {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("LiveSound")
    }
}

/// How a live source's pictures are coded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveCodec {
    /// H.264's access units in Annex B.
    H264,
    /// Whole JPEG pictures.
    Mjpeg,
}

impl LiveCodec {
    fn id(self) -> ffmpeg::codec::Id {
        match self {
            LiveCodec::H264 => ffmpeg::codec::Id::H264,
            LiveCodec::Mjpeg => ffmpeg::codec::Id::MJPEG,
        }
    }
}

/// A live source's picture as it came, coded.
#[derive(Debug, Clone)]
pub struct LivePicture {
    pub codec: LiveCodec,
    pub data: Vec<u8>,
    /// It needs no picture before it to decode.
    pub key: bool,
    /// When it is due; none to show it as it comes.
    pub at: Option<Instant>,
}

/// Which colour a raw picture has: at half its width, and at its height
/// (4:2:2) or half (4:2:0).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sampling {
    Yuv422,
    Yuv420,
}

/// A live source's picture as it came, uncompressed: planes of a byte a
/// sample, each row straight after the last. The colour planes are half
/// the width, rounded up, and as [`Sampling`] says in height.
#[derive(Debug, Clone)]
pub struct LiveRaw {
    pub width: u32,
    pub height: u32,
    pub sampling: Sampling,
    pub y: Vec<u8>,
    pub cb: Vec<u8>,
    pub cr: Vec<u8>,
    /// The matrix its colours are in.
    pub matrix: frame::Matrix,
    /// Its values span 0 to 255 rather than 16 to 235.
    pub full_range: bool,
    /// When to show the whole picture, for raw video from the network its
    /// last line's due time; none to show it as it comes. One that comes
    /// later than this shows at once.
    pub at: Option<Instant>,
}

impl LiveRaw {
    /// Its planes in an FFmpeg picture with its colours said; none where a
    /// plane is shorter than its size needs.
    fn frame(&self) -> Option<ffmpeg::frame::Video> {
        use ffmpeg::color::{Range, Space};
        let pixel = match self.sampling {
            Sampling::Yuv422 => ffmpeg::format::Pixel::YUV422P,
            Sampling::Yuv420 => ffmpeg::format::Pixel::YUV420P,
        };
        let mut frame = ffmpeg::frame::Video::new(pixel, self.width, self.height);
        for (plane, samples) in [&self.y, &self.cb, &self.cr].into_iter().enumerate() {
            let width = frame.plane_width(plane) as usize;
            let height = frame.plane_height(plane) as usize;
            if samples.len() < width * height {
                return None;
            }
            let stride = frame.stride(plane);
            let rows = frame.data_mut(plane);
            for (row, from) in samples.chunks_exact(width).take(height).enumerate() {
                rows[row * stride..row * stride + width].copy_from_slice(from);
            }
        }
        frame.set_color_space(match self.matrix {
            frame::Matrix::Bt601 => Space::SMPTE170M,
            frame::Matrix::Bt709 => Space::BT709,
            frame::Matrix::Bt2020 => Space::BT2020NCL,
        });
        frame.set_color_range(if self.full_range {
            Range::JPEG
        } else {
            Range::MPEG
        });
        Some(frame)
    }
}

/// What a live source hands the player.
#[derive(Debug)]
pub enum LiveItem {
    /// A coded picture, for the player to decode.
    Coded(LivePicture),
    /// A picture to show as it is, as it comes: this side's own camera's,
    /// as a Mac gives it in a call.
    Ready(VideoFrame),
    /// An uncompressed picture, shown at its due time with no decoder:
    /// raw video from the network.
    Raw(LiveRaw),
}

impl From<LivePicture> for LiveItem {
    fn from(picture: LivePicture) -> Self {
        Self::Coded(picture)
    }
}

/// Waits up to the time given for a live source's next picture.
pub type LivePictures = Box<dyn FnMut(Duration) -> Option<LiveItem> + Send>;

/// Asks the interface to draw a live source's window now: called as each
/// picture is ready, so it shows without waiting for the next look.
#[derive(Clone)]
pub struct LiveWake(pub Arc<dyn Fn() + Send + Sync>);

impl std::fmt::Debug for LiveWake {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("LiveWake")
    }
}

/// Where a live source's pictures come from, as a network video stream
/// plaa watches: taken by the player that opens it, once.
#[derive(Clone)]
pub struct LiveVideo {
    pictures: Arc<Mutex<Option<LivePictures>>>,
    /// How its pictures are coded, when that is known before they come.
    codec: Option<LiveCodec>,
}

impl LiveVideo {
    pub fn new(pictures: LivePictures) -> Self {
        Self {
            pictures: Arc::new(Mutex::new(Some(pictures))),
            codec: None,
        }
    }

    /// Says the pictures come coded as `codec`, so the player opens their decoder as the source opens, before the first picture comes.
    #[must_use]
    pub fn coded_as(mut self, codec: LiveCodec) -> Self {
        self.codec = Some(codec);
        self
    }

    fn take(&self) -> Option<LivePictures> {
        self.pictures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

impl std::fmt::Debug for LiveVideo {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("LiveVideo")
    }
}

#[derive(Debug, Clone)]
pub struct Options {
    /// Decode video on the graphics card where it can.
    pub hardware: bool,
    pub volume: f32,
    pub muted: bool,
    /// Where to start.
    pub start: Option<Duration>,
    /// Start paused rather than playing.
    pub paused: bool,
    /// Preferred languages, most wanted first.
    pub audio_languages: Vec<String>,
    pub subtitle_languages: Vec<String>,
    /// The output device to play through, by id; the system's default
    /// when none.
    pub audio_device: Option<String>,
    /// Which version to play, where the source offers several.
    pub quality: Quality,
    /// Reads web pages with yt-dlp, when it is installed.
    pub web: bool,
    /// The web page yt-dlp read for the source already, so opening it
    /// again, as in another quality, does not ask it again.
    pub page: Option<Arc<Page>>,
    /// A live source's sound.
    pub live: Option<LiveSound>,
    /// A live source's pictures.
    pub live_video: Option<LiveVideo>,
    /// Wakes the interface as a live source's picture is ready to show.
    pub live_wake: Option<LiveWake>,
}

/// Which of a source's versions to play, as an HLS stream's qualities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Quality {
    /// The best there is.
    #[default]
    Best,
    /// The best whose picture is at most this many lines tall, else the
    /// smallest.
    AtMost(u32),
    /// Sound alone.
    AudioOnly,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            hardware: true,
            volume: 1.0,
            muted: false,
            start: None,
            paused: false,
            audio_languages: Vec::new(),
            subtitle_languages: Vec::new(),
            audio_device: None,
            quality: Quality::Best,
            web: true,
            page: None,
            live: None,
            live_video: None,
            live_wake: None,
        }
    }
}

/// What the player tells the interface, from its own threads.
#[derive(Debug, Clone)]
pub enum Event {
    Opened {
        info: Arc<MediaInfo>,
        /// The file's cover art, decoded.
        cover: Option<Arc<Picture>>,
    },
    Failed(String),
    /// Video decodes on this graphics card API, such as "vaapi", or on
    /// the processor. Comes again, with none, where the card turns out not
    /// to decode a stream.
    Decoding(Option<&'static str>),
    /// The audio output could not open, so the file plays silently.
    NoSound(String),
    /// The source is a web page yt-dlp read: what it says of itself, and
    /// the qualities it comes in.
    Page(Arc<Page>),
    /// The source is a list of web pages, such as a playlist, for the
    /// interface to play one at a time, and what the list is called.
    List(Option<String>, Vec<Entry>),
    /// The source looks like a web page, and plaa reads those with
    /// yt-dlp, which is not installed.
    NeedsYtDlp,
    /// Playback reached the end.
    Ended,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Status {
    pub position: Duration,
    pub duration: Option<Duration>,
    pub paused: bool,
    pub ended: bool,
    /// Waiting for data, as a stream does over a slow network.
    pub buffering: bool,
    /// How far ahead the source has been read.
    pub buffered: Option<Duration>,
    pub speed: f64,
    /// The streams playing: picture, sound and subtitles.
    pub video: Option<usize>,
    pub audio: Option<usize>,
    pub subtitles: Option<usize>,
    /// A seek was asked for and has yet to be made, so the position is
    /// about to jump.
    pub seeking: bool,
}

pub(crate) enum Command {
    Seek {
        position: f64,
        exact: bool,
    },
    /// The timeline's handle moved to `Shared::scrub_to`.
    Scrub,
    /// The drag ended.
    EndScrub,
    /// Plays through this output device, by id, or the system's default.
    SetAudioDevice(Option<String>),
    SelectVideo(usize),
    SelectAudio(Option<usize>),
    SelectSubtitles(Option<usize>),
    /// Plays this edit of the file, or all of it when none, from this
    /// many seconds of the edited time.
    SetEdit(Option<Arc<Edit>>, f64),
}

/// What the player's threads and its handle share.
pub(crate) struct Shared {
    pub clock: Arc<Clock>,
    pub video: Mutex<frame::Queue>,
    pub video_room: Condvar,
    pub audio: Mutex<Option<Arc<audio::Shared>>>,
    /// Where a copy of what plays goes, for every output the player opens.
    pub copy: Mutex<Option<audio::SoundCopy>>,
    pub cues: Mutex<Cues>,
    /// Picture subtitles decoded ahead of the clock.
    pub picture_cues: Mutex<PictureCues>,
    /// The ASS track libass draws, when it shows.
    pub ass: Mutex<Option<crate::ass::AssTrack>>,
    /// The latest seek's serial: older packets, pictures and sound are
    /// dropped.
    pub serial: AtomicU64,
    /// Seeks asked for that the reader has yet to make.
    pub seeks: AtomicU64,
    /// The media time read up to, as f64 bits: NaN when unknown.
    pub buffered: AtomicU64,
    /// Where an exact seek lands, for its serial: decoders drop what comes
    /// before it.
    pub target: Mutex<Option<(u64, f64)>>,
    /// The latest picture decoded, shown or not: its serial and media time.
    pub decoded: Mutex<(u64, f64)>,
    /// Where the timeline's handle is while it is dragged.
    pub scrub_to: Mutex<Option<f64>>,
    /// Plays from the first time again on reaching the second.
    pub ab_loop: Mutex<Option<(f64, f64)>>,
    /// The cues of the subtitle file beside the video that shows, all read
    /// at once, in place of the video's own.
    pub file_cues: Mutex<Option<Arc<Vec<Cue>>>>,
    /// Set to stop every thread, and to cut FFmpeg's reads short.
    pub stop: Arc<AtomicBool>,
    /// The playback speed, as f64 bits.
    pub speed: AtomicU64,
    /// The quality to choose, which may change until the source is open.
    pub quality: Mutex<Quality>,
    /// The edit playing, if the file is edited: its time is what the
    /// clock, pictures and sound count in.
    pub edit: Mutex<Option<Arc<Edit>>>,
    /// The edit playing mixes files, so its picture and sound are read
    /// apart, and sound is placed exactly.
    pub mixed: AtomicBool,
    /// The processor took over a stream the graphics card could not
    /// decode, which the reader has yet to say.
    pub fell_back: AtomicBool,
    /// The file playing, if it is one, for sound an edit mixes in from it.
    pub file: Option<PathBuf>,
    pub state: Mutex<State>,
    /// Wakes the interface as a live source's picture is ready.
    pub wake: Option<LiveWake>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct State {
    pub info: Option<Arc<MediaInfo>>,
    pub has_video: bool,
    pub has_audio: bool,
    /// The reader reached the end of the file.
    pub read_all: bool,
    pub ended: bool,
    pub video: Option<usize>,
    pub audio: Option<usize>,
    pub subtitles: Option<usize>,
    /// How long the edit playing lasts, if the file is edited.
    pub edited: Option<Duration>,
    /// The source is live: its pictures show at their own times, and the
    /// clock never waits for them.
    pub live: bool,
}

impl Shared {
    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn video(&self) -> MutexGuard<'_, frame::Queue> {
        self.video.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Plays through `output` from now on, handing it where the copy of
    /// what plays goes.
    pub fn use_output(&self, output: Option<Arc<audio::Shared>>) {
        if let Some(output) = &output {
            output.set_copy(
                self.copy
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone(),
            );
        }
        *self.audio.lock().unwrap_or_else(PoisonError::into_inner) = output;
    }

    pub fn audio_output(&self) -> Option<Arc<audio::Shared>> {
        self.audio
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn cues(&self) -> MutexGuard<'_, Cues> {
        self.cues.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn ass(&self) -> MutexGuard<'_, Option<crate::ass::AssTrack>> {
        self.ass.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn picture_cues(&self) -> MutexGuard<'_, PictureCues> {
        self.picture_cues
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub fn speed(&self) -> f64 {
        f64::from_bits(self.speed.load(Ordering::Relaxed))
    }

    pub fn stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    pub fn quality(&self) -> Quality {
        *self.quality.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// How long playback lasts: the edit's length, else the file's.
    pub fn duration(&self) -> Option<Duration> {
        let state = self.state();
        state
            .edited
            .or_else(|| state.info.as_ref().and_then(|info| info.duration))
    }

    /// The file's time at `seconds` of what plays: none while a clip from
    /// another file plays.
    pub fn source_time(&self, seconds: f64) -> Option<f64> {
        match &*self.edit.lock().unwrap_or_else(PoisonError::into_inner) {
            Some(edit) => match edit.locate(seconds) {
                Some((OWN, time)) => Some(time),
                Some(_) => None,
                None => Some(seconds),
            },
            None => Some(seconds),
        }
    }

    /// Where exact seeking of `serial` lands, if it does.
    pub fn target(&self, serial: u64) -> Option<f64> {
        let target = *self.target.lock().unwrap_or_else(PoisonError::into_inner);
        target.and_then(|(of, position)| (of == serial).then_some(position))
    }

    /// A live picture is ready to show: the interface draws now.
    pub fn wake(&self) {
        if let Some(wake) = &self.wake {
            (wake.0)();
        }
    }
}

/// A playing file. Dropping it stops playback and its threads.
pub struct Player {
    shared: Arc<Shared>,
    commands: Sender<Command>,
    reader: Option<JoinHandle<()>>,
    source: Source,
}

impl Player {
    /// Starts opening `source`; `events` hears how it goes, from another
    /// thread.
    pub fn open(source: Source, options: Options, events: impl Fn(Event) + Send + 'static) -> Self {
        crate::init();
        // A live source of pictures alone is live from the start: were it
        // marked so only as its reader begins, the window asking for a
        // picture just then would have the clock wait for pictures, as a
        // file's does, and nothing would end the wait.
        let live = source.is_live() && options.live.is_none() && options.live_video.is_some();
        let shared = Arc::new(Shared {
            clock: Arc::new(Clock::new()),
            video: Mutex::new(frame::Queue::default()),
            video_room: Condvar::new(),
            audio: Mutex::new(None),
            copy: Mutex::new(None),
            cues: Mutex::new(Cues::default()),
            picture_cues: Mutex::new(PictureCues::default()),
            ass: Mutex::new(None),
            serial: AtomicU64::new(0),
            seeks: AtomicU64::new(0),
            buffered: AtomicU64::new(f64::NAN.to_bits()),
            target: Mutex::new(None),
            decoded: Mutex::new((0, 0.0)),
            scrub_to: Mutex::new(None),
            ab_loop: Mutex::new(None),
            file_cues: Mutex::new(None),
            stop: Arc::new(AtomicBool::new(false)),
            speed: AtomicU64::new(1.0f64.to_bits()),
            quality: Mutex::new(options.quality),
            edit: Mutex::new(None),
            mixed: AtomicBool::new(false),
            fell_back: AtomicBool::new(false),
            file: match &source {
                Source::File(path) => Some(path.clone()),
                _ => None,
            },
            state: Mutex::new(State {
                live,
                ..State::default()
            }),
            wake: options.live_wake.clone(),
        });
        let (commands, receiver) = mpsc::channel();
        let reader = {
            let shared = shared.clone();
            let source = source.clone();
            std::thread::Builder::new()
                .name("plaa-read".into())
                .spawn(move || {
                    read(source, options, shared.clone(), receiver, Box::new(events));
                    // Seeks still asked for will never be made.
                    shared.seeks.store(0, Ordering::Relaxed);
                })
                .ok()
        };
        Self {
            shared,
            commands,
            reader,
            source,
        }
    }

    pub fn source(&self) -> &Source {
        &self.source
    }

    pub fn info(&self) -> Option<Arc<MediaInfo>> {
        self.shared.state().info.clone()
    }

    pub fn play(&self) {
        let ended = self.shared.state().ended;
        if ended {
            self.seek(Duration::ZERO, false);
        }
        self.shared.clock.set_paused(false);
    }

    pub fn pause(&self) {
        self.shared.clock.set_paused(true);
    }

    pub fn toggle(&self) {
        if self.shared.clock.paused() {
            self.play();
        } else {
            self.pause();
        }
    }

    pub fn paused(&self) -> bool {
        self.shared.clock.paused()
    }

    /// Moves to `position`: to the keyframe before it when not `exact`,
    /// quicker while dragging along the timeline.
    pub fn seek(&self, position: Duration, exact: bool) {
        let duration = self.shared.duration();
        let position = match duration {
            Some(duration) => position.min(duration),
            None => position,
        };
        {
            let mut state = self.shared.state();
            state.ended = false;
        }
        self.shared.seeks.fetch_add(1, Ordering::Relaxed);
        let _ = self.commands.send(Command::Seek {
            position: position.as_secs_f64(),
            exact,
        });
    }

    /// Moves by `seconds`, back when negative.
    pub fn seek_by(&self, seconds: f64) {
        let now = self.shared.clock.now();
        self.seek(Duration::from_secs_f64((now + seconds).max(0.0)), true);
    }

    /// Follows the timeline's handle while it is dragged to `position`:
    /// pictures land exactly there and only move the way it goes, the
    /// clock held meanwhile. `end_scrub` lets go.
    pub fn scrub(&self, position: Duration) {
        let duration = self.shared.duration();
        let position = match duration {
            Some(duration) => position.min(duration),
            None => position,
        };
        self.shared.state().ended = false;
        self.shared.clock.hold(true);
        *self
            .shared
            .scrub_to
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(position.as_secs_f64());
        let _ = self.commands.send(Command::Scrub);
    }

    /// Plays from `from` again each time playback reaches `to`, or stops
    /// looping.
    pub fn set_ab_loop(&self, between: Option<(Duration, Duration)>) {
        *self
            .shared
            .ab_loop
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = between
            .filter(|(from, to)| from < to)
            .map(|(from, to)| (from.as_secs_f64(), to.as_secs_f64()));
    }

    /// Ends a drag: lands where the handle was let go, then plays on if
    /// playing.
    pub fn end_scrub(&self) {
        let _ = self.commands.send(Command::EndScrub);
    }

    /// Plays through output device `device`, by its id, or the system's
    /// default when none.
    pub fn set_audio_device(&self, device: Option<String>) {
        let _ = self.commands.send(Command::SetAudioDevice(device));
    }

    /// Hands a copy of what plays to `to`, from the output device's
    /// thread, or to nothing.
    pub fn set_copy(&self, to: Option<audio::SoundCopy>) {
        *self
            .shared
            .copy
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = to.clone();
        if let Some(output) = self.shared.audio_output() {
            output.set_copy(to);
        }
    }

    pub fn set_volume(&self, volume: f32) {
        if let Some(output) = self.shared.audio_output() {
            output.set_volume(volume);
        }
    }

    pub fn set_muted(&self, muted: bool) {
        if let Some(output) = self.shared.audio_output() {
            output.set_muted(muted);
        }
    }

    /// Plays at `speed` times, keeping the sound's pitch.
    pub fn set_speed(&self, speed: f64) {
        let speed = speed.clamp(0.1, 16.0);
        self.shared.speed.store(speed.to_bits(), Ordering::Relaxed);
        self.shared.clock.set_rate(speed);
    }

    /// The quality to choose among the source's, if it has yet to choose:
    /// for when the screen it shows on is known only after it starts
    /// opening.
    pub fn prefer(&self, quality: Quality) {
        *self
            .shared
            .quality
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = quality;
    }

    /// Shows picture stream `stream`, as another of the source's variants,
    /// with its own sound if it has some.
    pub fn select_video(&self, stream: usize) {
        let _ = self.commands.send(Command::SelectVideo(stream));
    }

    pub fn select_audio(&self, stream: Option<usize>) {
        let _ = self.commands.send(Command::SelectAudio(stream));
    }

    pub fn select_subtitles(&self, stream: Option<usize>) {
        let _ = self.commands.send(Command::SelectSubtitles(stream));
    }

    /// Plays `edit` of the file, or all of it when none, from `position`
    /// of the edited time. Positions and the duration count in the
    /// edit's time from then on.
    pub fn set_edit(&self, edit: Option<Arc<Edit>>, position: Duration) {
        {
            let mut state = self.shared.state();
            state.edited = edit
                .as_ref()
                .map(|edit| Duration::from_secs_f64(edit.duration()));
            state.ended = false;
        }
        *self
            .shared
            .edit
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = edit.clone();
        self.shared.seeks.fetch_add(1, Ordering::Relaxed);
        let _ = self
            .commands
            .send(Command::SetEdit(edit, position.as_secs_f64()));
    }

    /// The media time now: of the edit, if the file is edited.
    pub fn position(&self) -> Duration {
        let seconds = self.shared.clock.now().max(0.0);
        let duration = self.shared.duration();
        let position = Duration::from_secs_f64(seconds);
        match duration {
            Some(duration) => position.min(duration),
            None => position,
        }
    }

    /// Media seconds a second the position moves at now: the speed while
    /// playing, none while paused or waiting for sound.
    pub fn pace(&self) -> f64 {
        self.shared.clock.pace()
    }

    /// The `count` frames heard last, mixed to one channel, and their
    /// rate, for a visualizer; None while nothing is heard.
    pub fn heard(&self, count: usize) -> Option<(Vec<f32>, u32)> {
        let output = self.shared.audio_output()?;
        Some((output.heard(count)?, output.rate))
    }

    /// How far ahead the source has been read, if known.
    pub fn buffered(&self) -> Option<Duration> {
        let seconds = f64::from_bits(self.shared.buffered.load(Ordering::Relaxed));
        (seconds.is_finite() && seconds >= 0.0).then(|| Duration::from_secs_f64(seconds))
    }

    pub fn status(&self) -> Status {
        check_ended(&self.shared);
        let state = self.shared.state().clone();
        let position = self.position();
        let buffered = self.buffered();
        let paused = self.shared.clock.paused();
        let buffering = !paused
            && self
                .shared
                .clock
                .waited()
                .is_some_and(|waited| waited >= BUFFERING_SHOWN);
        Status {
            position,
            duration: self.shared.duration(),
            paused,
            ended: state.ended,
            buffering,
            buffered,
            speed: self.shared.speed(),
            video: state.video,
            audio: state.audio,
            subtitles: state.subtitles,
            seeking: self.shared.seeks.load(Ordering::Relaxed) > 0,
        }
    }

    /// The picture to draw now. Called on every frame the interface draws.
    pub fn picture(&self) -> Option<Arc<VideoFrame>> {
        let now = self.shared.clock.now();
        let running = self.shared.clock.running();
        let (shown, first_of_seek, ran_dry) = {
            let mut video = self.shared.video();
            let first = video.has_new();
            let shown = video.take_due(now);
            let ran_dry = video.is_empty() && !video.finished;
            video.note_dry(ran_dry && running && !first);
            (shown, first, ran_dry)
        };
        self.shared.video_room.notify_all();
        let (has_audio, read_all, live) = {
            let state = self.shared.state();
            (state.has_audio, state.read_all, state.live)
        };
        // Without sound, the clock starts from the first picture after a
        // seek, so it does not run ahead while that is decoded.
        if first_of_seek
            && !has_audio
            && !live
            && let Some(shown) = &shown
        {
            self.shared.clock.anchor(shown.position, Instant::now());
        }
        // Nor does it run on once the source has run out of pictures, as a
        // stream does: it waits for the source to read ahead, as for sound.
        // Pictures decoding slower than they play still have packets read.
        let starved = self
            .buffered()
            .is_none_or(|read| read.as_secs_f64() < now + STARVED);
        if !has_audio && !live && ran_dry && !read_all && starved && self.shared.clock.running() {
            self.shared.clock.wait();
        }
        shown
    }

    /// When the interface should draw again: the next picture's time while
    /// playing, at once when a picture after a seek waits, or `None` when
    /// nothing will change by itself.
    pub fn next_redraw(&self) -> Option<Instant> {
        let soon = || Some(Instant::now() + Duration::from_millis(10));
        let now = self.shared.clock.now();
        let video = self.shared.video();
        if video.has_new() || video.has_due(now) {
            return Some(Instant::now());
        }
        let due = video.next_due();
        let waiting = video.waiting();
        drop(video);
        if self.shared.clock.still() {
            // Pictures on their way after a seek, or while the timeline is
            // dragged, show as they come.
            let seeking = waiting && self.shared.state().has_video;
            return if seeking || self.shared.clock.held() {
                soon()
            } else {
                None
            };
        }
        match due.and_then(|due| self.shared.clock.instant_of(due)) {
            Some(at) => Some(at),
            // Waiting for a live picture that wakes the window as it is
            // ready: look again only in case one never does.
            None if self.shared.wake.is_some() && self.shared.state().live => {
                Some(Instant::now() + LIVE_LOOK)
            }
            // Waiting for pictures: look again soon.
            None => soon(),
        }
    }

    /// The picture subtitle showing now.
    pub fn subtitle_picture(&self) -> Option<Arc<SubtitlePicture>> {
        let now = self.shared.source_time(self.shared.clock.now())?;
        if let Some(track) = self.shared.ass().as_mut() {
            return track.render(now);
        }
        self.shared.picture_cues().at(now)
    }

    /// The subtitle text showing now.
    pub fn subtitle(&self) -> Option<Cue> {
        let now = self.shared.source_time(self.shared.clock.now())?;
        let file = self
            .shared
            .file_cues
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(cues) = file {
            return subtitle::showing(&cues, now).cloned();
        }
        self.shared.cues().at(now).cloned()
    }

    /// The picture shown, as RGBA, for saving a frame.
    pub fn snapshot(&self) -> Option<(u32, u32, Vec<u8>)> {
        self.shared.video().shown()?.to_rgba()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        log_played(&self.shared, &self.source.name(), "until closed");
        self.shared.stop.store(true, Ordering::Relaxed);
        self.shared.video_room.notify_all();
        if let Some(output) = self.shared.audio_output() {
            output.wake();
        }
        // The reader joins the decoders; a stuck network read is cut short
        // by the stop flag through FFmpeg's interrupt callback.
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

/// Logs how the pictures played, `how` far: those shown, those passed over
/// as they came too late, the times the decoder ran dry while playing, and
/// the time since the first showed.
fn log_played(shared: &Shared, name: &str, how: &str) {
    let video = shared.video();
    if video.shown_count == 0 {
        return;
    }
    let took = video
        .first_shown
        .map_or(0.0, |first| first.elapsed().as_secs_f64());
    eprintln!(
        "plaa: played {name} {how}: {} pictures shown, {} passed over late, \
         ran dry {} times, in {took:.1} s",
        video.shown_count, video.passed_over, video.ran_dry
    );
}

/// How far ahead a source reads before playing on after a wait, in
/// seconds of media time.
const READY: f64 = 2.0;

/// How far ahead a stream over a network reads at most: in media time,
/// and in memory.
const STREAM_AHEAD: f64 = 30.0;
const STREAM_BYTES: usize = 128 * 1024 * 1024;

/// A source read less than this far past the clock has run out.
const STARVED: f64 = 0.1;

/// Waits shorter than this, as after most seeks, are not worth showing.
const BUFFERING_SHOWN: Duration = Duration::from_millis(300);

/// The streams being decoded, each with its packet queue and thread.
pub(crate) struct Decoders {
    pub video: Option<(usize, Arc<PacketQueue>, JoinHandle<()>)>,
    pub audio: Option<(usize, Arc<PacketQueue>, JoinHandle<()>)>,
    pub subtitles: Option<(usize, SubtitleSink)>,
    /// The picture and the sound are read apart, as for an edit that
    /// mixes files.
    pub apart: bool,
}

/// Where a subtitle track's packets go.
pub(crate) enum SubtitleSink {
    Decoder(decode::SubtitleDecoder),
    /// To libass, through `Shared::ass`, by the stream's time base.
    Ass(ffmpeg::Rational),
}

impl Decoders {
    fn queues(&self) -> impl Iterator<Item = &Arc<PacketQueue>> {
        self.video
            .iter()
            .map(|(_, queue, _)| queue)
            .chain(self.audio.iter().map(|(_, queue, _)| queue))
    }

    /// Whether enough is read ahead of `now` for now. Streams over a
    /// network read much further ahead than files, to ride out the
    /// network slowing down.
    fn has_enough(&self, network: bool, now: f64) -> bool {
        let total: usize = self.queues().map(|queue| queue.bytes()).sum();
        if network {
            total > STREAM_BYTES || self.read_to().is_some_and(|end| end - now >= STREAM_AHEAD)
        } else {
            total > 24 * 1024 * 1024 || self.queues().all(|queue| queue.has_enough())
        }
    }

    /// The media time the source has been read up to. An input's streams
    /// are read in step, so for one input, the latest packet's, as a stream
    /// with nothing for a while would hold back the earliest. Inputs read
    /// apart get as far as the one behind.
    fn read_to(&self) -> Option<f64> {
        if self.sound_apart() || self.apart {
            self.queues().try_fold(f64::INFINITY, |earliest, queue| {
                Some(earliest.min(queue.end()?))
            })
        } else {
            self.queues()
                .filter_map(|queue| queue.end())
                .reduce(f64::max)
        }
    }

    /// The streams decoding, which a part's end waits for.
    fn playing(&self) -> Vec<usize> {
        self.video
            .iter()
            .chain(&self.audio)
            .map(|(index, ..)| *index)
            .collect()
    }

    /// Whether the sound plays from an input of its own.
    fn sound_apart(&self) -> bool {
        self.audio
            .as_ref()
            .is_some_and(|(index, ..)| *index >= SOUND_TRACKS)
    }

    fn stop_audio(&mut self) {
        if let Some((_, queue, thread)) = self.audio.take() {
            queue.close();
            let _ = thread.join();
        }
    }

    fn stop_video(&mut self) {
        if let Some((_, queue, thread)) = self.video.take() {
            queue.close();
            let _ = thread.join();
        }
    }

    fn stop(&mut self) {
        self.stop_audio();
        self.stop_video();
    }

    /// Lets the reader skip every stream nothing plays, which over a
    /// network is not fetched at all: an HLS stream's other qualities.
    fn skip_unused(&self, inputs: &mut Inputs) {
        let playing = [
            self.video.as_ref().map(|(index, ..)| *index),
            self.audio.as_ref().map(|(index, ..)| *index),
            self.subtitles.as_ref().map(|(index, _)| *index),
        ];
        for (input, first, _) in inputs.each_mut() {
            for index in 0..input.nb_streams() as usize {
                let skipped = !playing.contains(&Some(first + index));
                crate::ffi::set_skipped(input, index, skipped);
            }
        }
    }
}

/// Packets read without a decoding timestamp, in an order that may run
/// ahead of their pictures', count as past a part's end only this far
/// past it.
const REORDERED: f64 = 1.0;

/// A stream this far past a part's end while another has yet to reach it
/// takes the other as done too, as when the other's sound ends early.
const LAGGING: f64 = 3.0;

/// Where the reader is among the parts of the file it plays: the part its
/// packets are for, and the streams playing that have read past its end.
struct Reading {
    spans: Vec<Span>,
    current: usize,
    passed: Vec<usize>,
    /// For an edit that mixes files, its lanes, read in place of these
    /// parts.
    mixed: Option<Mixed>,
}

impl Reading {
    /// Reads `spans`, or all of the file when none.
    fn new(spans: Vec<Span>) -> Self {
        Self {
            spans: if spans.is_empty() {
                vec![Span::WHOLE]
            } else {
                spans
            },
            current: 0,
            passed: Vec::new(),
            mixed: None,
        }
    }

    fn span(&self) -> Span {
        self.spans[self.current]
    }

    fn has_next(&self) -> bool {
        self.current + 1 < self.spans.len()
    }

    /// The part `seconds` of the edited time is in, and the file's time
    /// there.
    fn locate(&self, seconds: f64) -> (usize, f64) {
        let index = self
            .spans
            .iter()
            .position(|span| seconds < span.to + span.shift)
            .unwrap_or(self.spans.len() - 1);
        let span = self.spans[index];
        (index, (seconds - span.shift).clamp(span.from, span.to))
    }

    /// Starts reading part `index` from the file's time `seconds`.
    fn go_to(&mut self, index: usize, inputs: &mut Inputs, seconds: f64) {
        self.current = index;
        self.passed.clear();
        inputs.seek(seconds);
    }

    /// Notes that `stream` read a packet at `seconds` of the file, by its
    /// decoding time when `decoding`. Returns whether that is past the
    /// part's end, so the packet belongs to no clip here.
    fn passes(&mut self, stream: usize, seconds: f64, decoding: bool, playing: &[usize]) -> bool {
        let end = self.span().to;
        let margin = if decoding { 0.0 } else { REORDERED };
        if seconds < end + margin {
            return false;
        }
        if seconds >= end + LAGGING {
            self.passed = playing.to_vec();
        } else if !self.passed.contains(&stream) {
            self.passed.push(stream);
        }
        true
    }

    /// Whether enough is read ahead of `now` for now, so reading rests.
    /// A wait for the source ends by this too: once reading rests, nothing
    /// more comes to end it.
    fn has_enough(&self, decoders: &Decoders, network: bool, now: f64) -> bool {
        match &self.mixed {
            Some(mixed) => mixed.has_enough(decoders),
            None => decoders.has_enough(network, now),
        }
    }

    /// Whether every stream playing has read past the part's end.
    fn finished(&self, playing: &[usize]) -> bool {
        playing.iter().all(|stream| self.passed.contains(stream))
    }
}

/// The reading thread: opens the source, starts the decoders and feeds
/// them until stopped.
/// How much live sound waits for the output, little, so it is heard soon
/// after it arrives.
const LIVE_AHEAD: Duration = Duration::from_millis(40);

/// How much live sound is taken at a time.
const LIVE_CHUNK: Duration = Duration::from_millis(10);

/// Plays a live source's sound as it comes, at the output's rate: it has
/// no duration and cannot seek, and it plays from where it is on a new
/// output, as the sound arrives at that one's rate.
fn read_live(
    source: &Source,
    options: Options,
    shared: &Arc<Shared>,
    commands: &Receiver<Command>,
    events: &dyn Fn(Event),
) {
    let Some(live) = options.live.clone() else {
        match options.live_video.clone() {
            Some(video) => read_live_video(source, &options, &video, shared, commands, events),
            None => events(Event::Failed("nothing sends this sound".to_owned())),
        }
        return;
    };
    let open = |device: Option<&str>| {
        let output =
            audio::Output::open(shared.clock.clone(), options.volume, options.muted, device)
                .unwrap_or_else(|error| {
                    events(Event::NoSound(error.to_string()));
                    audio::Output::silent(shared.clock.clone(), options.volume, options.muted)
                });
        let pull = (live.0)(output.shared.rate);
        shared.use_output(Some(output.shared.clone()));
        (output, pull)
    };
    let (mut output, mut pull) = open(options.audio_device.as_deref());
    let info = Arc::new(MediaInfo {
        format: source.name(),
        audio: vec![crate::info::AudioTrack {
            sample_rate: output.shared.rate,
            channels: 2,
            layout: "stereo".to_owned(),
            ..crate::info::AudioTrack::default()
        }],
        ..MediaInfo::default()
    });
    shared.state().info = Some(info.clone());
    events(Event::Opened { info, cover: None });
    shared.clock.set_paused(options.paused);
    let mut position = 0.0;
    while !shared.stopping() {
        for command in commands.try_iter() {
            if let Command::SetAudioDevice(device) = command {
                // Volume and mute as they are now.
                let (volume, muted) = output.shared.volume();
                drop(output);
                (output, pull) = open(device.as_deref());
                output.shared.set_volume(volume);
                output.shared.set_muted(muted);
            }
        }
        let sound = &output.shared;
        let rate = sound.rate.max(1);
        let ahead = (LIVE_AHEAD.as_secs_f64() * f64::from(rate)) as usize;
        if shared.clock.paused() || sound.queued() >= ahead {
            if sound.queued() > 0 {
                shared.clock.end_wait();
            }
            std::thread::sleep(LIVE_CHUNK / 2);
            continue;
        }
        let frames = (LIVE_CHUNK.as_secs_f64() * f64::from(rate)) as usize;
        let mut two = vec![0.0f32; frames * 2];
        pull(&mut two);
        // Its two channels on the output's first two.
        let channels = usize::from(sound.channels.max(1));
        let samples: Vec<f32> = two
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|frame| {
                (0..channels).map(move |channel| frame.get(channel).copied().unwrap_or(0.0))
            })
            .collect();
        let serial = shared.serial.load(Ordering::Relaxed);
        let step = 1.0 / f64::from(rate);
        if sound.push(serial, position, step, samples, &shared.stop) {
            position += frames as f64 * step;
        }
        shared.clock.end_wait();
    }
}

/// How long the reader waits for a live source's next picture before it
/// looks whether to stop.
const LIVE_WAIT: Duration = Duration::from_millis(50);

/// How long a live source's window waits for its next picture before it
/// looks again, when each picture wakes it as it is ready.
const LIVE_LOOK: Duration = Duration::from_millis(100);

/// Shows a live source's pictures, with no sound, each when it is due on
/// the clock, which runs from when the source opened: one late shows as
/// soon as it is decoded, a raw one as it comes, and one ready to show,
/// as it comes, in place of any still waiting. It has no duration and cannot seek; paused, it lets
/// the pictures go, and plays on from the next key picture.
fn read_live_video(
    source: &Source,
    options: &Options,
    video: &LiveVideo,
    shared: &Arc<Shared>,
    commands: &Receiver<Command>,
    events: &dyn Fn(Event),
) {
    let Some(mut pictures) = video.take() else {
        events(Event::Failed("nothing sends this video".to_owned()));
        return;
    };
    let opened = Instant::now();
    {
        let mut state = shared.state();
        state.live = true;
        state.has_audio = false;
    }
    shared.clock.anchor(0.0, opened);
    shared.clock.set_paused(options.paused);
    let failed = |error: &dyn std::fmt::Display| {
        events(Event::Failed(format!("cannot decode the video: {error}")));
    };
    // The decoder starts opening now when the source says how its pictures are coded, so it is ready, or nearly, as the first comes.
    let mut decoder = match video.codec {
        Some(codec) => match LiveDecoder::open(codec, options.hardware, shared) {
            Ok(opening) => Some(opening),
            Err(error) => return failed(&error),
        },
        None => None,
    };
    // How the pictures come, as the window was last told: coded, or ready
    // to show, with their size.
    let mut announced: Option<Option<LiveCodec>> = None;
    let mut ready_size = None;
    let mut need_key = true;
    let stop = |decoder: &mut Option<LiveDecoder>| {
        if let Some(decoder) = decoder.take() {
            decoder.stop();
        }
    };
    let tell = |info: &Arc<MediaInfo>| {
        let mut state = shared.state();
        state.info = Some(info.clone());
        state.has_video = true;
        state.video = Some(0);
    };
    // The clock keeps to the time since the source opened, as a pause or
    // another speed moved it.
    let keep_clock = || {
        let now = Instant::now();
        let real = now.saturating_duration_since(opened).as_secs_f64();
        if (shared.clock.at(now) - real).abs() > 0.05 {
            shared.clock.anchor(real, now);
        }
    };
    while !shared.stopping() {
        // Nothing asked of the player changes what a live picture shows.
        for _ in commands.try_iter() {}
        match decoder.as_mut().and_then(LiveDecoder::opened) {
            Some(Ok(device)) => events(Event::Decoding(device)),
            Some(Err(error)) => return failed(&error),
            None => {}
        }
        let picture = match pictures(LIVE_WAIT) {
            None => continue,
            Some(LiveItem::Coded(picture)) => picture,
            Some(item @ (LiveItem::Ready(_) | LiveItem::Raw(_))) => {
                if shared.clock.paused() {
                    continue;
                }
                // The window fits the first picture, and again pictures
                // of another size; coded ones after these start afresh.
                let size = match &item {
                    LiveItem::Ready(frame) => (frame.width, frame.height),
                    LiveItem::Raw(raw) => (raw.width, raw.height),
                    LiveItem::Coded(_) => continue,
                };
                if announced != Some(None) || ready_size != Some(size) {
                    let info = live_info(source, ffmpeg::codec::Id::RAWVIDEO, size);
                    tell(&info);
                    stop(&mut decoder);
                    if announced.is_none() {
                        events(Event::Opened { info, cover: None });
                    }
                    announced = Some(None);
                    ready_size = Some(size);
                    need_key = true;
                }
                keep_clock();
                match item {
                    LiveItem::Ready(mut frame) => {
                        let position = opened.elapsed().as_secs_f64();
                        frame.position = position;
                        frame.serial = shared.serial.load(Ordering::Relaxed);
                        shared.buffered.store(position.to_bits(), Ordering::Relaxed);
                        shared.video().push_live(frame);
                    }
                    LiveItem::Raw(raw) => show_raw(&raw, opened, shared),
                    LiveItem::Coded(_) => {}
                }
                shared.wake();
                continue;
            }
        };
        if shared.clock.paused() {
            need_key = true;
            if let Some(decoder) = &mut decoder {
                decoder.forget_waiting();
            }
            continue;
        }
        if need_key && !picture.key {
            continue;
        }
        need_key = false;
        // The window fits the first picture, and again a stream that
        // changed its coding.
        if announced != Some(Some(picture.codec)) {
            let Some(size) = decode::live_picture_size(picture.codec.id(), &picture.data) else {
                need_key = true;
                continue;
            };
            let info = live_info(source, picture.codec.id(), size);
            tell(&info);
            // One already opening or open for this coding, as one opened with the source, goes on.
            if decoder
                .as_ref()
                .is_none_or(|decoder| decoder.codec != picture.codec)
            {
                stop(&mut decoder);
                match LiveDecoder::open(picture.codec, options.hardware, shared) {
                    Ok(opening) => decoder = Some(opening),
                    Err(error) => return failed(&error),
                }
            }
            if announced.is_none() {
                events(Event::Opened { info, cover: None });
            }
            announced = Some(Some(picture.codec));
        }
        let Some(decoder) = &mut decoder else {
            continue;
        };
        keep_clock();
        let position = picture
            .at
            .unwrap_or_else(Instant::now)
            .saturating_duration_since(opened)
            .as_secs_f64();
        let time = (position * 1e6) as i64;
        let mut packet = ffmpeg::Packet::copy(&picture.data);
        packet.set_pts(Some(time));
        packet.set_dts(Some(time));
        if picture.key {
            packet.set_flags(ffmpeg::packet::Flags::KEY);
        }
        shared.buffered.store(position.to_bits(), Ordering::Relaxed);
        let serial = shared.serial.load(Ordering::Relaxed);
        decoder.put(Item::Packet(serial, Span::WHOLE, packet));
    }
    stop(&mut decoder);
}

/// Queues `raw` to show at its due time, as the time since the source
/// `opened`, waiting for room as a decoder does; one with none shows at
/// once, in place of any waiting.
fn show_raw(raw: &LiveRaw, opened: Instant, shared: &Arc<Shared>) {
    let Some(frame) = raw.frame() else {
        return;
    };
    let serial = shared.serial.load(Ordering::Relaxed);
    let position = raw
        .at
        .unwrap_or_else(Instant::now)
        .saturating_duration_since(opened)
        .as_secs_f64();
    let aspect = f64::from(raw.width) / f64::from(raw.height.max(1));
    let Ok(picture) = VideoFrame::wrap(frame, serial, position, aspect, 0) else {
        return;
    };
    shared.buffered.store(position.to_bits(), Ordering::Relaxed);
    let mut video = shared.video();
    if raw.at.is_none() {
        video.push_live(picture);
        return;
    }
    while video.is_full() && video.serial() == serial && !shared.stopping() {
        video = shared
            .video_room
            .wait_timeout(video, Duration::from_millis(20))
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
    video.push(picture);
}

/// What opening a live source's decoder gives: its packet queue and thread, and the graphics card API it decodes on.
type LiveOpened = Result<(decode::Started, Option<&'static str>), ffmpeg::Error>;

/// A live source's picture decoder, opened on a thread of its own, as opening one on a graphics card can take most of a second: the reader goes on taking pictures meanwhile and keeps them until it has opened.
struct LiveDecoder {
    codec: LiveCodec,
    /// Its opening, until that has ended and been seen to.
    opening: Option<JoinHandle<LiveOpened>>,
    /// The packets that came while it opened, in order.
    waiting: Vec<Item>,
    /// Its packet queue and thread, once it has opened.
    started: Option<decode::Started>,
}

impl LiveDecoder {
    /// Starts opening a decoder for `codec`, on the graphics card if `hardware` and one opens.
    fn open(codec: LiveCodec, hardware: bool, shared: &Arc<Shared>) -> std::io::Result<Self> {
        let shared = shared.clone();
        let opening = std::thread::Builder::new()
            .name("plaa-video-open".into())
            .spawn(move || decode::spawn_live_video(codec.id(), hardware, shared))?;
        Ok(Self {
            codec,
            opening: Some(opening),
            waiting: Vec::new(),
            started: None,
        })
    }

    /// Once its opening has ended, hands it the packets that waited and gives the graphics card API it decodes on, or why it could not open; nothing while it opens, or after.
    fn opened(&mut self) -> Option<Result<Option<&'static str>, ffmpeg::Error>> {
        if !self.opening.as_ref()?.is_finished() {
            return None;
        }
        let opened = self.opening.take()?.join();
        Some(
            opened
                .unwrap_or(Err(ffmpeg::Error::Bug))
                .map(|((queue, thread), device)| {
                    for item in self.waiting.drain(..) {
                        queue.put(item);
                    }
                    self.started = Some((queue, thread));
                    device
                }),
        )
    }

    /// Hands it `item`, or keeps that until it has opened.
    fn put(&mut self, item: Item) {
        match &self.started {
            Some((queue, _)) => queue.put(item),
            None => self.waiting.push(item),
        }
    }

    /// Lets go of what waits for it to open, as a pause lets pictures go.
    fn forget_waiting(&mut self) {
        self.waiting.clear();
    }

    /// Stops it, waiting for it to open first if it is opening.
    fn stop(mut self) {
        if let Some(opening) = self.opening.take() {
            self.started = opening
                .join()
                .ok()
                .and_then(Result::ok)
                .map(|(started, _)| started);
        }
        if let Some((queue, thread)) = self.started.take() {
            queue.close();
            let _ = thread.join();
        }
    }
}

/// What a live source's window is told it shows: one video track of
/// `codec`, `width` by `height`.
fn live_info(
    source: &Source,
    codec: ffmpeg::codec::Id,
    (width, height): (u32, u32),
) -> Arc<MediaInfo> {
    let codec = ffmpeg::decoder::find(codec);
    Arc::new(MediaInfo {
        format: source.name(),
        video: vec![crate::info::VideoTrack {
            track: crate::info::Track {
                codec: codec
                    .map(|codec| codec.name().to_owned())
                    .unwrap_or_default(),
                codec_name: codec
                    .map(|codec| codec.description().to_owned())
                    .unwrap_or_default(),
                default: true,
                ..crate::info::Track::default()
            },
            width,
            height,
            aspect: f64::from(width) / f64::from(height.max(1)),
            ..crate::info::VideoTrack::default()
        }],
        ..MediaInfo::default()
    })
}

fn read(
    source: Source,
    options: Options,
    shared: Arc<Shared>,
    commands: Receiver<Command>,
    events: Box<dyn Fn(Event) + Send>,
) {
    if source.is_live() {
        read_live(&source, options, &shared, &commands, &*events);
        return;
    }
    let Some(opened) = inputs::open(&source, &options, &shared, &*events) else {
        return;
    };
    let mut inputs = opened.inputs;
    let mut info = MediaInfo::read(&inputs.main);
    let sound = inputs
        .sound
        .as_ref()
        .map(|(sound, _)| MediaInfo::read(sound));
    inputs::merge(&mut info, sound, opened.page.as_deref());
    let subtitle_files = match &source {
        Source::File(path) => read_subtitle_files(path, &mut info),
        Source::Url(_) | Source::Live { .. } => Vec::new(),
    };
    let info = Arc::new(info);
    let start = inputs.start;

    let video_stream = decode::pick_video(&info, shared.quality());
    // The output opens before the decoders, which resample to its format.
    let audio_stream = decode::pick_audio(&info.audio_with(video_stream), &options.audio_languages);
    let mut output = None;
    if audio_stream.is_some() {
        match audio::Output::open(
            shared.clock.clone(),
            options.volume,
            options.muted,
            options.audio_device.as_deref(),
        ) {
            Ok(opened) => output = Some(opened),
            Err(error) => {
                events(Event::NoSound(error.to_string()));
                output = Some(audio::Output::silent(
                    shared.clock.clone(),
                    options.volume,
                    options.muted,
                ));
            }
        }
    }
    shared.use_output(output.as_ref().map(|output| output.shared.clone()));

    let mut decoders = Decoders {
        video: None,
        audio: None,
        subtitles: None,
        apart: false,
    };
    start_video(
        video_stream,
        &inputs.main,
        start,
        options.hardware,
        &shared,
        &mut decoders,
        &events,
    );
    start_audio(
        audio_stream,
        &inputs,
        output.as_ref(),
        &shared,
        &mut decoders,
    );
    let subtitle_stream = decode::pick_subtitles(&info, &options.subtitle_languages);
    // The frame picture subtitles are placed in, unless they say: the
    // video's.
    let canvas = info
        .video
        .iter()
        .find(|track| !track.cover)
        .map_or((1920, 1080), |track| (track.width, track.height));
    let showing = Subtitles {
        input: &inputs.main,
        info: &info,
        start,
        canvas,
        files: &subtitle_files,
    }
    .choose(subtitle_stream, &shared, &mut decoders);
    let cover = info
        .cover()
        .and_then(|track| decode::cover(&inputs.main, track.track.index))
        .or(opened.thumbnail)
        .map(Arc::new);
    decoders.skip_unused(&mut inputs);
    {
        let mut state = shared.state();
        state.info = Some(info.clone());
        state.subtitles = showing;
    }
    if decoders.video.is_none() && decoders.audio.is_none() {
        events(Event::Failed(
            "nothing in this file can be played".to_owned(),
        ));
        return;
    }
    events(Event::Opened {
        info: info.clone(),
        cover,
    });

    // Starts like a seek, so the clock waits for the first sound or
    // picture, and for the source to read ahead.
    shared.clock.stall();
    shared.clock.wait();
    shared.clock.set_paused(options.paused);
    let mut reading = Reading::new(Vec::new());
    if let Some(at) = options.start.filter(|_| info.seekable) {
        seek(
            &mut inputs,
            &mut reading,
            &shared,
            &mut decoders,
            at.as_secs_f64(),
            true,
        );
    }

    let mut read_all = false;
    let mut announced_end = false;
    let mut scrub: Option<Scrub> = None;
    // Where playback was last time round, to see it reach a loop's end.
    let mut played = shared.clock.now();
    let mut packet = ffmpeg::Packet::empty();
    let network = source.is_url();
    while !shared.stopping() {
        if shared.fell_back.swap(false, Ordering::Relaxed) {
            events(Event::Decoding(None));
        }
        let now = shared.clock.now();
        let read_to = decoders.read_to();
        shared
            .buffered
            .store(read_to.unwrap_or(f64::NAN).to_bits(), Ordering::Relaxed);
        // Waiting for the source: on once it has read far enough ahead,
        // or as far as it will.
        if shared.clock.waited().is_some()
            && (read_all
                || reading.has_enough(&decoders, network, now)
                || read_to.is_some_and(|end| end - now >= READY))
        {
            shared.clock.end_wait();
        }
        let between = *shared
            .ab_loop
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // A handle dragged onto the end is not playing past it.
        if let Some((from, to)) = between
            && info.seekable
            && scrub.is_none()
            && played_past(to, played, now)
        {
            seek(
                &mut inputs,
                &mut reading,
                &shared,
                &mut decoders,
                from,
                true,
            );
            read_all = false;
            announced_end = false;
            shared.state().read_all = false;
        }
        played = shared.clock.now();
        if info.seekable
            && scrub.is_some()
            && steer(
                &mut scrub,
                &mut inputs,
                &mut reading,
                &shared,
                &mut decoders,
            )
        {
            read_all = false;
            announced_end = false;
            shared.state().read_all = false;
        }
        // Commands first, waiting for one only while there is nothing to
        // read for now, and not long while the timeline is dragged.
        let idle = read_all || reading.has_enough(&decoders, network, now);
        let wait = if scrub.is_some() { 4 } else { 20 };
        let command = if idle {
            match commands.recv_timeout(Duration::from_millis(wait)) {
                Ok(command) => Some(command),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            commands.try_recv().ok()
        };
        if let Some(command) = command {
            match command {
                Command::Seek { position, exact } => {
                    if info.seekable {
                        seek(
                            &mut inputs,
                            &mut reading,
                            &shared,
                            &mut decoders,
                            position,
                            exact,
                        );
                        read_all = false;
                        announced_end = false;
                        shared.state().read_all = false;
                    }
                    shared.seeks.fetch_sub(1, Ordering::Relaxed);
                }
                Command::Scrub => {
                    if !info.seekable {
                        *shared
                            .scrub_to
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner) = None;
                        shared.clock.hold(false);
                    } else if steer(
                        &mut scrub,
                        &mut inputs,
                        &mut reading,
                        &shared,
                        &mut decoders,
                    ) {
                        read_all = false;
                        announced_end = false;
                        shared.state().read_all = false;
                    }
                }
                Command::EndScrub => match &mut scrub {
                    Some(scrub) => scrub.ending = true,
                    None => shared.clock.hold(false),
                },
                Command::SelectVideo(index) => {
                    decoders.stop_video();
                    start_video(
                        Some(index),
                        &inputs.main,
                        start,
                        options.hardware,
                        &shared,
                        &mut decoders,
                        &events,
                    );
                    // A variant with sound of its own plays it.
                    let tracks = info.audio_with(Some(index));
                    let playing = decoders.audio.as_ref().map(|(index, ..)| *index);
                    if !tracks
                        .iter()
                        .any(|track| Some(track.track.index) == playing)
                    {
                        decoders.stop_audio();
                        start_audio(
                            decode::pick_audio(&tracks, &options.audio_languages),
                            &inputs,
                            output.as_ref(),
                            &shared,
                            &mut decoders,
                        );
                    }
                    decoders.skip_unused(&mut inputs);
                    keep_other_sound(&reading, output.as_ref(), &shared, &mut decoders);
                    let now = shared.clock.now().max(0.0);
                    if info.seekable {
                        seek(&mut inputs, &mut reading, &shared, &mut decoders, now, true);
                        read_all = false;
                        shared.state().read_all = false;
                    }
                }
                Command::SelectAudio(index) => {
                    decoders.stop_audio();
                    start_audio(index, &inputs, output.as_ref(), &shared, &mut decoders);
                    decoders.skip_unused(&mut inputs);
                    // Back to where it was, so the new track starts in step.
                    let now = shared.clock.now().max(0.0);
                    if info.seekable {
                        seek(&mut inputs, &mut reading, &shared, &mut decoders, now, true);
                        read_all = false;
                        shared.state().read_all = false;
                    }
                }
                Command::SetAudioDevice(device) => {
                    decoders.stop_audio();
                    let (volume, muted) = output
                        .as_ref()
                        .map_or((options.volume, options.muted), |output| {
                            output.shared.volume()
                        });
                    let playing = shared.state().audio.or(audio_stream);
                    // The old stream closes before the new one opens.
                    drop(output.take());
                    match audio::Output::open(
                        shared.clock.clone(),
                        volume,
                        muted,
                        device.as_deref(),
                    ) {
                        Ok(opened) => output = Some(opened),
                        Err(error) => {
                            events(Event::NoSound(error.to_string()));
                            output =
                                Some(audio::Output::silent(shared.clock.clone(), volume, muted));
                        }
                    }
                    shared.use_output(output.as_ref().map(|output| output.shared.clone()));
                    start_audio(playing, &inputs, output.as_ref(), &shared, &mut decoders);
                    decoders.skip_unused(&mut inputs);
                    keep_other_sound(&reading, output.as_ref(), &shared, &mut decoders);
                    let now = shared.clock.now().max(0.0);
                    if info.seekable {
                        seek(&mut inputs, &mut reading, &shared, &mut decoders, now, true);
                        read_all = false;
                        shared.state().read_all = false;
                    }
                }
                Command::SetEdit(edit, position) => {
                    // A web page's picture and sound read apart are not
                    // edited.
                    if inputs.sound.is_none() {
                        let mixed = edit
                            .clone()
                            .filter(|edit| edit.is_mixed())
                            .and_then(|edit| {
                                let Source::File(path) = &source else {
                                    return None;
                                };
                                Some(Mixed::new(
                                    edit,
                                    path.clone(),
                                    options.hardware,
                                    (decoders.video.is_some(), decoders.audio.is_some()),
                                ))
                            });
                        let was_mixed = reading.mixed.is_some();
                        let spans = edit
                            .as_deref()
                            .filter(|_| mixed.is_none())
                            .map(Edit::spans)
                            .unwrap_or_default();
                        reading = Reading::new(spans);
                        if let Some(mixed) = mixed {
                            // The sound of other files plays even where the
                            // file edited has none.
                            if decoders.audio.is_none()
                                && let Some((path, number)) = mixed.first_sound()
                            {
                                if output.is_none() {
                                    output = Some(open_output(&shared, &options, &*events));
                                    shared.use_output(
                                        output.as_ref().map(|output| output.shared.clone()),
                                    );
                                }
                                start_other_audio(
                                    &path,
                                    number,
                                    output.as_ref(),
                                    &shared,
                                    &mut decoders,
                                );
                            }
                            shared.mixed.store(true, Ordering::Relaxed);
                            decoders.apart = true;
                            reading.mixed = Some(mixed);
                        } else if was_mixed {
                            // Back to the file's own streams.
                            shared.mixed.store(false, Ordering::Relaxed);
                            decoders.apart = false;
                            let video = decoders.video.as_ref().map(|(index, ..)| *index);
                            let audio = decoders.audio.as_ref().map(|(index, ..)| *index);
                            decoders.stop();
                            start_video(
                                video,
                                &inputs.main,
                                start,
                                options.hardware,
                                &shared,
                                &mut decoders,
                                &events,
                            );
                            start_audio(
                                audio.filter(|index| *index != OTHER_SOUND),
                                &inputs,
                                output.as_ref(),
                                &shared,
                                &mut decoders,
                            );
                            decoders.skip_unused(&mut inputs);
                        }
                    }
                    if info.seekable {
                        seek(
                            &mut inputs,
                            &mut reading,
                            &shared,
                            &mut decoders,
                            position,
                            true,
                        );
                        read_all = false;
                        announced_end = false;
                        shared.state().read_all = false;
                    }
                    shared.seeks.fetch_sub(1, Ordering::Relaxed);
                }
                Command::SelectSubtitles(index) => {
                    let showing = Subtitles {
                        input: &inputs.main,
                        info: &info,
                        start,
                        canvas,
                        files: &subtitle_files,
                    }
                    .choose(index, &shared, &mut decoders);
                    shared.state().subtitles = showing;
                    decoders.skip_unused(&mut inputs);
                    // A track's lines already passed show again from where
                    // it is; a file's are all there already.
                    let now = shared.clock.now().max(0.0);
                    if info.seekable && decoders.subtitles.is_some() {
                        seek(&mut inputs, &mut reading, &shared, &mut decoders, now, true);
                        read_all = false;
                        shared.state().read_all = false;
                    }
                }
            }
            continue;
        }
        if idle {
            if read_all && !announced_end && check_ended(&shared) {
                announced_end = true;
                log_played(&shared, &source.name(), "to the end");
                events(Event::Ended);
            }
            continue;
        }
        if let Some(mixed) = &mut reading.mixed {
            let serial = shared.serial.load(Ordering::Relaxed);
            mixed.read(serial, &mut decoders, &shared);
            if mixed.read_all() {
                read_all = true;
                shared.state().read_all = true;
            }
            continue;
        }
        // Sound read apart from the picture keeps up with it.
        let sound_apart = decoders.sound_apart();
        let from_sound = sound_apart
            && !inputs.sound_read
            && (inputs.main_read || {
                let end = |queue: Option<&(usize, Arc<PacketQueue>, JoinHandle<()>)>| {
                    queue
                        .and_then(|(_, queue, _)| queue.end())
                        .unwrap_or(f64::MIN)
                };
                end(decoders.audio.as_ref()) <= end(decoders.video.as_ref())
            });
        let (input, first, input_start) = match (&mut inputs.sound, from_sound) {
            (Some((sound, sound_start)), true) => (sound, SOUND_TRACKS, *sound_start),
            _ => (&mut inputs.main, 0, start),
        };
        match packet.read(input) {
            Ok(()) => {
                let serial = shared.serial.load(Ordering::Relaxed);
                let index = first + packet.stream();
                let queue = decoders
                    .video
                    .iter()
                    .chain(&decoders.audio)
                    .find(|(stream, _, _)| *stream == index)
                    .map(|(_, queue, _)| queue);
                if let Some(queue) = queue {
                    let span = reading.span();
                    let playing = decoders.playing();
                    let past = span.to.is_finite()
                        && packet_order(input, &packet, input_start).is_some_and(
                            |(seconds, decoding)| {
                                reading.passes(index, seconds, decoding, &playing)
                            },
                        );
                    if !past {
                        if let Some(end) = packet_end(input, &packet, input_start) {
                            queue.reached(end.min(span.to) + span.shift);
                        }
                        let taken = std::mem::replace(&mut packet, ffmpeg::Packet::empty());
                        queue.put(Item::Packet(serial, span, taken));
                    } else if reading.finished(&playing) {
                        // On to the next part, or that was the last.
                        if reading.has_next() {
                            let next = reading.current + 1;
                            let from = reading.spans[next].from;
                            reading.go_to(next, &mut inputs, from);
                        } else {
                            for queue in decoders.queues() {
                                queue.put(Item::End(serial));
                            }
                            read_all = true;
                            shared.state().read_all = true;
                        }
                    }
                } else if first == 0 {
                    feed_subtitles(&mut decoders, &shared, &packet, start);
                }
            }
            Err(ffmpeg::Error::Exit) => break,
            Err(ffmpeg::Error::InvalidData) => {}
            Err(error) => {
                if shared.stopping() {
                    break;
                }
                if error != ffmpeg::Error::Eof {
                    eprintln!("plaa: reading {}: {error}", source.name());
                }
                // The file ended before a part did: on to the next.
                if !from_sound && reading.has_next() {
                    let next = reading.current + 1;
                    let from = reading.spans[next].from;
                    reading.go_to(next, &mut inputs, from);
                    continue;
                }
                // That input is done: its streams' decoders hear so.
                let serial = shared.serial.load(Ordering::Relaxed);
                let (from, to) = if from_sound {
                    inputs.sound_read = true;
                    (SOUND_TRACKS, usize::MAX)
                } else {
                    inputs.main_read = true;
                    (0, SOUND_TRACKS)
                };
                for (index, queue, _) in decoders.video.iter().chain(&decoders.audio) {
                    if (from..to).contains(index) {
                        queue.put(Item::End(serial));
                    }
                }
                read_all = inputs.main_read && (inputs.sound_read || !sound_apart);
                shared.state().read_all = read_all;
            }
        }
    }
    decoders.stop();
    drop(output);
}

/// Decodes the picture of stream `index`, and notes the stream that
/// shows: none when it will not decode.
fn start_video(
    index: Option<usize>,
    input: &ffmpeg::format::context::Input,
    start: f64,
    hardware: bool,
    shared: &Arc<Shared>,
    decoders: &mut Decoders,
    events: &dyn Fn(Event),
) {
    let mut chosen = None;
    // What an earlier stream's decoder did.
    shared.fell_back.store(false, Ordering::Relaxed);
    if let Some(index) = index {
        match decode::spawn_video(input, index, start, hardware, shared.clone()) {
            Ok(((queue, thread), device)) => {
                decoders.video = Some((index, queue, thread));
                chosen = Some(index);
                events(Event::Decoding(device));
            }
            Err(error) => eprintln!("plaa: video stream {index}: {error}"),
        }
    }
    let mut state = shared.state();
    state.video = chosen;
    state.has_video = chosen.is_some();
}

/// Decodes audio track `index` into `output`, and notes the track that
/// plays: none when there is no output or the track will not decode.
fn start_audio(
    index: Option<usize>,
    inputs: &Inputs,
    output: Option<&audio::Output>,
    shared: &Arc<Shared>,
    decoders: &mut Decoders,
) {
    let mut chosen = None;
    if let (Some(index), Some(output)) = (index, output) {
        let (input, local, start) = inputs.locate(index);
        match decode::spawn_audio(input, local, start, output.shared.clone(), shared.clone()) {
            Ok((queue, thread)) => {
                decoders.audio = Some((index, queue, thread));
                chosen = Some(index);
            }
            Err(error) => eprintln!("plaa: audio stream {index}: {error}"),
        }
    }
    let mut state = shared.state();
    state.audio = chosen;
    state.has_audio = chosen.is_some();
}

/// A drag along the timeline: where its pictures are headed.
struct Scrub {
    /// The exact target pictures and sound go to, for `serial`.
    target: f64,
    serial: u64,
    /// When the seek for `serial` began.
    since: Instant,
    /// The drag ended: land on the last position, then let the clock go.
    ending: bool,
}

/// How long a drag waits for a seek's picture before seeking again.
const PATIENCE: Duration = Duration::from_secs(1);

/// How far ahead decoding goes on rather than seeking, in a file without
/// an index of its keyframes.
const DECODE_ON: f64 = 1.0;

/// Moves a drag's pictures toward the handle. Ahead of them, with no
/// keyframe between, decoding goes on to it; otherwise a seek lands
/// exactly on it, once the last seek's picture has come, so pictures
/// follow the handle instead of starting over from a keyframe at every
/// move. Returns whether it sought.
fn steer(
    scrub: &mut Option<Scrub>,
    inputs: &mut Inputs,
    reading: &mut Reading,
    shared: &Shared,
    decoders: &mut Decoders,
) -> bool {
    let video_stream = decoders.video.as_ref().map(|(index, ..)| *index);
    let wanted = *shared
        .scrub_to
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let Some(wanted) = wanted else {
        return false;
    };
    let serial = shared.serial.load(Ordering::Relaxed);
    let Some(current) = scrub else {
        seek(inputs, reading, shared, decoders, wanted, true);
        *scrub = Some(Scrub {
            target: wanted,
            serial: shared.serial.load(Ordering::Relaxed),
            since: Instant::now(),
            ending: false,
        });
        return true;
    };
    let same = current.serial == serial;
    if current.target == wanted {
        if current.ending
            && (!same || arrived(shared, serial, wanted) || current.since.elapsed() > PATIENCE)
        {
            *shared
                .scrub_to
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = None;
            *scrub = None;
            shared.clock.hold(false);
        }
        return false;
    }
    if same
        && wanted > current.target
        && decodes_on(
            &inputs.main,
            reading,
            shared,
            video_stream,
            inputs.start,
            current,
            wanted,
        )
    {
        *shared.target.lock().unwrap_or_else(PoisonError::into_inner) = Some((serial, wanted));
        shared.clock.jump(wanted);
        if let Some(output) = shared.audio_output() {
            output.discard_before(serial, wanted);
        }
        current.target = wanted;
        return false;
    }
    if same && !arrived(shared, serial, current.target) && current.since.elapsed() < PATIENCE {
        return false;
    }
    seek(inputs, reading, shared, decoders, wanted, true);
    current.target = wanted;
    current.serial = shared.serial.load(Ordering::Relaxed);
    current.since = Instant::now();
    true
}

/// Whether decoding on reaches `wanted` sooner than a seek would: no
/// keyframe lies between it and where the decoder is, within the part of
/// the file being read.
fn decodes_on(
    input: &ffmpeg::format::context::Input,
    reading: &Reading,
    shared: &Shared,
    video_stream: Option<usize>,
    start: f64,
    scrub: &Scrub,
    wanted: f64,
) -> bool {
    // Sound alone seeks quickly, and an edit mixing files seeks each lane.
    let Some(stream) = video_stream.filter(|_| reading.mixed.is_none()) else {
        return false;
    };
    let (part, wanted) = reading.locate(wanted);
    let (target_part, target) = reading.locate(scrub.target);
    if part != target_part || part != reading.current {
        return false;
    }
    let span = reading.spans[part];
    let keyframe = |seconds| crate::ffi::keyframe_before(input, stream, seconds, start);
    let (of, decoded) = *shared
        .decoded
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    // Before its first picture, the decoder starts from the target's
    // keyframe.
    let reached = if of == scrub.serial {
        if !span.holds(decoded) {
            return false;
        }
        decoded - span.shift
    } else {
        keyframe(target).unwrap_or(target)
    };
    match keyframe(wanted) {
        Some(keyframe) => keyframe <= reached + 1e-3,
        None => wanted - reached <= DECODE_ON,
    }
}

/// Whether a seek of `serial` has reached `target`: its picture shown, so
/// the next seek does not throw it away unseen, or for sound alone, its
/// sound come.
fn arrived(shared: &Shared, serial: u64, target: f64) -> bool {
    if shared.state().has_video {
        let (of, decoded) = *shared
            .decoded
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let video = shared.video();
        // Pictures kept start at most half a frame before the target.
        let decoded = of == serial && decoded >= target - 0.05;
        (decoded && video.settled(serial, target)) || (video.serial() == serial && video.finished)
    } else {
        shared
            .audio_output()
            .is_none_or(|output| output.reached(serial))
    }
}

/// Where subtitle files beside a video are numbered from among its tracks,
/// past any stream a file has.
pub const SUBTITLE_FILE_TRACKS: usize = 1 << 20;

/// Reads the subtitle files beside the video at `path` and lists them
/// among `info`'s subtitle tracks. Returns their cues, by their track
/// number less `SUBTITLE_FILE_TRACKS`.
fn read_subtitle_files(path: &Path, info: &mut MediaInfo) -> Vec<SubtitleFile> {
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut all = Vec::new();
    for file in subtitle::beside(path) {
        let Some((mut track, cues)) = decode::read_subtitle_file(&file) else {
            continue;
        };
        let (language, forced) = subtitle::file_language(&stem, &file, decode::is_language_code);
        track.index = SUBTITLE_FILE_TRACKS + all.len();
        track.language = language;
        track.forced = forced;
        info.subtitles.push(crate::info::SubtitleTrack {
            track,
            text: true,
            file: Some(file.clone()),
        });
        all.push(SubtitleFile {
            path: file,
            cues: Arc::new(cues),
        });
    }
    all
}

/// A subtitle file beside the video: where it is, and its lines as text.
struct SubtitleFile {
    path: PathBuf,
    cues: Arc<Vec<Cue>>,
}

/// Subtitle track `index`, when it is a file's.
fn subtitle_file(files: &[SubtitleFile], index: usize) -> Option<&SubtitleFile> {
    index
        .checked_sub(SUBTITLE_FILE_TRACKS)
        .and_then(|number| files.get(number))
}

/// What choosing a subtitle track needs to know of the file.
struct Subtitles<'a> {
    input: &'a ffmpeg::format::context::Input,
    info: &'a MediaInfo,
    start: f64,
    /// The video's size, which picture subtitles are placed in.
    canvas: (u32, u32),
    files: &'a [SubtitleFile],
}

impl Subtitles<'_> {
    /// Shows subtitle track `index`, or none: a file beside the video, as
    /// text or drawn by libass, the video's own ASS drawn by libass, or
    /// FFmpeg's decoder's text and pictures. Returns the track showing.
    fn choose(
        &self,
        index: Option<usize>,
        shared: &Shared,
        decoders: &mut Decoders,
    ) -> Option<usize> {
        shared.cues().clear();
        shared.picture_cues().clear();
        *shared.ass() = None;
        *shared
            .file_cues
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        decoders.subtitles = None;
        let index = index?;
        // libass draws over a picture; sound alone has none to draw on.
        let drawn = self.info.has_video() && crate::ass::available();
        let (canvas, video) = (ass_canvas(self.canvas), self.canvas);
        if let Some(file) = subtitle_file(self.files, index) {
            let styled = file.path.extension().is_some_and(|extension| {
                matches!(
                    extension.to_string_lossy().to_lowercase().as_str(),
                    "ass" | "ssa"
                )
            });
            let track = (drawn && styled)
                .then(|| std::fs::read(&file.path).ok())
                .flatten()
                .and_then(|contents| crate::ass::AssTrack::read(&contents, canvas, video));
            match track {
                Some(track) => *shared.ass() = Some(track),
                None => {
                    *shared
                        .file_cues
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner) = Some(file.cues.clone());
                }
            }
            return Some(index);
        }
        let stream = self.input.stream(index)?;
        let styled = self.info.subtitles.iter().any(|track| {
            track.track.index == index && matches!(track.track.codec.as_str(), "ass" | "ssa")
        });
        if drawn && styled {
            let header = crate::ffi::stream_extradata(&stream).unwrap_or_default();
            if let Some(track) =
                crate::ass::AssTrack::new(&header, &fonts(self.input), canvas, video)
            {
                *shared.ass() = Some(track);
                decoders.subtitles = Some((index, SubtitleSink::Ass(stream.time_base())));
                return Some(index);
            }
        }
        let decoder =
            decode::SubtitleDecoder::new(self.input, index, self.start, self.canvas).ok()?;
        decoders.subtitles = Some((index, SubtitleSink::Decoder(decoder)));
        Some(index)
    }
}

/// The frame libass draws in: the video's, at least 1080 lines tall, so
/// lines over a small video are drawn sharp rather than enlarged.
fn ass_canvas((width, height): (u32, u32)) -> (u32, u32) {
    let scale = (1080.0 / f64::from(height.max(1))).max(1.0);
    (
        (f64::from(width) * scale).round() as u32,
        (f64::from(height) * scale).round() as u32,
    )
}

/// The fonts a file carries for its ASS subtitles: names and data.
fn fonts(input: &ffmpeg::format::context::Input) -> Vec<(String, Vec<u8>)> {
    input
        .streams()
        .filter(|stream| stream.parameters().medium() == ffmpeg::media::Type::Attachment)
        .filter_map(|stream| {
            let metadata = stream.metadata();
            let name = metadata.get("filename").unwrap_or_default().to_owned();
            let mime = metadata.get("mimetype").unwrap_or_default().to_lowercase();
            let lower = name.to_lowercase();
            let font = mime.contains("font")
                || mime.contains("opentype")
                || mime.contains("truetype")
                || [".ttf", ".otf", ".ttc"]
                    .iter()
                    .any(|ending| lower.ends_with(ending));
            font.then(|| Some((name, crate::ffi::stream_extradata(&stream)?)))
                .flatten()
        })
        .collect()
}

/// Notices the end of playback: everything read, decoded and played,
/// and holds the clock there.
fn check_ended(shared: &Shared) -> bool {
    let mut state = shared.state();
    if state.ended {
        return true;
    }
    // A seek asked for and not yet made, as playing again from the end
    // makes, leaves what was read there until it is: not the end.
    if !state.read_all || state.info.is_none() || shared.seeks.load(Ordering::Relaxed) > 0 {
        return false;
    }
    let video_done = !state.has_video || {
        let video = shared.video();
        video.finished && video.is_empty()
    };
    let audio_done =
        !state.has_audio || shared.audio_output().is_none_or(|output| output.drained());
    if video_done && audio_done {
        state.ended = true;
        drop(state);
        shared.clock.set_paused(true);
        return true;
    }
    false
}

/// Whether playback went from `played` on past `to`, not a seek past it.
fn played_past(to: f64, played: f64, now: f64) -> bool {
    played <= to && now >= to && now > played && now - played < 0.5
}

/// Moves the reader and every decoder to `position`, seconds from the
/// start of the file, or of the edit playing.
fn seek(
    inputs: &mut Inputs,
    reading: &mut Reading,
    shared: &Shared,
    decoders: &mut Decoders,
    position: f64,
    exact: bool,
) {
    let serial = shared.serial.fetch_add(1, Ordering::Relaxed) + 1;
    *shared.target.lock().unwrap_or_else(PoisonError::into_inner) =
        exact.then_some((serial, position));
    if reading.mixed.is_none() {
        let (part, source) = reading.locate(position);
        reading.go_to(part, inputs, source);
    }
    for queue in decoders.queues() {
        queue.clear();
    }
    shared.video().flush(serial);
    shared.video_room.notify_all();
    if let Some(output) = shared.audio_output() {
        output.flush(serial);
    }
    shared.cues().clear();
    shared.picture_cues().clear();
    if let Some((_, SubtitleSink::Decoder(decoder))) = &mut decoders.subtitles {
        decoder.flush();
    }
    shared.clock.jump(position);
    shared.clock.stall();
    shared.clock.wait();
    shared.state().ended = false;
    // Each lane moves to its own part, and its decoder to that part's
    // file.
    if let Some(mixed) = &mut reading.mixed {
        mixed.seek(position, serial, decoders);
    }
}

/// The audio decoder's stream number when it decodes another file's sound,
/// as the file edited has none.
const OTHER_SOUND: usize = usize::MAX;

/// Opens the sound output, or a silent one when none opens.
fn open_output(shared: &Shared, options: &Options, events: &dyn Fn(Event)) -> audio::Output {
    audio::Output::open(
        shared.clock.clone(),
        options.volume,
        options.muted,
        options.audio_device.as_deref(),
    )
    .unwrap_or_else(|error| {
        events(Event::NoSound(error.to_string()));
        audio::Output::silent(shared.clock.clone(), options.volume, options.muted)
    })
}

/// Decodes the sound of file `number` of an edit, at `path`, where the
/// file edited has none of its own.
fn start_other_audio(
    path: &Path,
    number: usize,
    output: Option<&audio::Output>,
    shared: &Arc<Shared>,
    decoders: &mut Decoders,
) {
    let Some(output) = output else {
        return;
    };
    let input = match ffmpeg::format::input(path) {
        Ok(input) => input,
        Err(error) => {
            eprintln!("plaa: opening {}: {error}", path.display());
            return;
        }
    };
    let info = MediaInfo::read(&input);
    let Some(index) = info.audio.first().map(|track| track.track.index) else {
        return;
    };
    let start = decode::start_seconds(&input);
    match decode::spawn_audio(&input, index, start, output.shared.clone(), shared.clone()) {
        Ok((queue, thread)) => {
            *queue.decoding() = number;
            decoders.audio = Some((OTHER_SOUND, queue, thread));
            shared.state().has_audio = true;
        }
        Err(error) => eprintln!("plaa: sound of {}: {error}", path.display()),
    }
}

/// In an edit that mixes files, decodes another file's sound again where
/// the file edited has none, once the decoders started over.
fn keep_other_sound(
    reading: &Reading,
    output: Option<&audio::Output>,
    shared: &Arc<Shared>,
    decoders: &mut Decoders,
) {
    if decoders.audio.is_none()
        && let Some((path, number)) = reading.mixed.as_ref().and_then(Mixed::first_sound)
    {
        start_other_audio(&path, number, output, shared, decoders);
    }
}

/// Hands `packet` to the subtitles showing, when it is theirs: the file
/// edited's, whose timestamps start at `start`.
pub(crate) fn feed_subtitles(
    decoders: &mut Decoders,
    shared: &Shared,
    packet: &ffmpeg::Packet,
    start: f64,
) {
    let Some((stream, sink)) = &mut decoders.subtitles else {
        return;
    };
    if *stream != packet.stream() {
        return;
    }
    match sink {
        SubtitleSink::Decoder(decoder) => {
            for decoded in decoder.decode(packet) {
                match decoded {
                    decode::Decoded::Text(cue) => shared.cues().add(cue),
                    decode::Decoded::Picture(cue) => {
                        shared.picture_cues().add(cue);
                    }
                    decode::Decoded::Clear(at) => {
                        shared.picture_cues().clear_from(at);
                    }
                }
            }
        }
        SubtitleSink::Ass(time_base) => {
            let milliseconds = |value: i64| {
                crate::info::seconds(value, *time_base).map(|seconds| (seconds * 1000.0) as i64)
            };
            let begins = packet
                .pts()
                .and_then(milliseconds)
                .map(|begins| begins - (start * 1000.0) as i64);
            if let (Some(begins), Some(track), Some(data)) =
                (begins, shared.ass().as_mut(), packet.data())
            {
                let lasts = milliseconds(packet.duration()).unwrap_or(0);
                track.add(data, begins, lasts);
            }
        }
    }
}

/// Where `packet` comes in the file's time, in seconds from the start:
/// by its decoding time where it has one, which is in order, else by its
/// presentation time. Says which.
pub(crate) fn packet_order(
    input: &ffmpeg::format::context::Input,
    packet: &ffmpeg::Packet,
    start: f64,
) -> Option<(f64, bool)> {
    let time_base = input.stream(packet.stream())?.time_base();
    let (time, decoding) = match packet.dts() {
        Some(dts) => (dts, true),
        None => (packet.pts()?, false),
    };
    Some((crate::info::seconds(time, time_base)? - start, decoding))
}

/// The media time `packet` lasts until, in seconds from the start.
pub(crate) fn packet_end(
    input: &ffmpeg::format::context::Input,
    packet: &ffmpeg::Packet,
    start: f64,
) -> Option<f64> {
    let time_base = input.stream(packet.stream())?.time_base();
    let begins = packet.pts().or(packet.dts())?;
    let seconds = crate::info::seconds(begins + packet.duration().max(0), time_base)?;
    Some(seconds - start)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture ready to show, 4 by 4.
    fn ready() -> VideoFrame {
        let mut picture = ffmpeg::frame::Video::new(ffmpeg::format::Pixel::NV12, 4, 4);
        picture.set_color_range(ffmpeg::color::Range::MPEG);
        match VideoFrame::wrap(picture, 0, 0.0, 1.0, 0) {
            Ok(frame) => frame,
            Err(_) => panic!("NV12 is read as it is"),
        }
    }

    #[test]
    fn a_loop_starts_again_only_once_playback_runs_past_its_end() {
        assert!(played_past(10.0, 9.98, 10.01));
        assert!(
            played_past(10.0, 10.0, 10.02),
            "from a handle let go on the end"
        );
        assert!(!played_past(10.0, 10.0, 10.0), "held on the end");
        assert!(!played_past(10.0, 4.0, 12.0), "a seek past the end");
        assert!(!played_past(10.0, 10.5, 10.52), "already past the end");
    }

    #[test]
    fn a_live_source_of_pictures_is_live_as_it_opens() {
        let (_sent, pictures) = mpsc::sync_channel::<LiveItem>(1);
        let options = Options {
            live_video: Some(LiveVideo::new(Box::new(move |timeout| {
                pictures.recv_timeout(timeout).ok()
            }))),
            ..Options::default()
        };
        let player = Player::open(
            Source::Live {
                id: "own".into(),
                name: "Own".into(),
            },
            options,
            |_| {},
        );
        // Before its reader has begun, a look for a picture leaves the
        // clock to run.
        assert!(player.shared.state().live);
        assert!(player.picture().is_none());
        assert!(player.shared.clock.waited().is_none());
    }

    #[test]
    fn a_ready_live_picture_shows_as_it_comes_and_wakes_the_window() {
        let (sent, pictures) = mpsc::sync_channel(2);
        let woken = Arc::new(AtomicU64::new(0));
        let options = Options {
            live_video: Some(LiveVideo::new(Box::new(move |timeout| {
                pictures.recv_timeout(timeout).ok()
            }))),
            live_wake: Some(LiveWake(Arc::new({
                let woken = woken.clone();
                move || {
                    woken.fetch_add(1, Ordering::Relaxed);
                }
            }))),
            ..Options::default()
        };
        let player = Player::open(
            Source::Live {
                id: "own".into(),
                name: "Own".into(),
            },
            options,
            |_| {},
        );
        sent.send(LiveItem::Ready(ready()))
            .expect("the player takes pictures");
        let started = Instant::now();
        let shown = loop {
            if let Some(shown) = player.picture() {
                break shown;
            }
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "the picture never showed"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!((shown.width, shown.height), (4, 4));
        assert!(woken.load(Ordering::Relaxed) >= 1, "the window was woken");
        let asked = player.next_redraw().expect("it looks again in time");
        assert!(
            asked > Instant::now() + Duration::from_millis(50),
            "it waits to be woken rather than looking again soon"
        );
    }

    /// A raw picture with no due time shows at once, and one with a due
    /// time when it is due, each as it is, planar in the colours it says.
    #[test]
    fn a_raw_live_picture_shows_when_it_is_due() {
        crate::init();
        let (sent, pictures) = mpsc::sync_channel(2);
        let options = Options {
            live_video: Some(LiveVideo::new(Box::new(move |timeout| {
                pictures.recv_timeout(timeout).ok()
            }))),
            ..Options::default()
        };
        let player = Player::open(
            Source::Live {
                id: "raw".into(),
                name: "Raw".into(),
            },
            options,
            |_| {},
        );
        let started = Instant::now();
        let shown_of_width = |width: u32, what: &str| loop {
            if let Some(shown) = player.picture()
                && shown.width == width
            {
                break shown;
            }
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "{what} never showed"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        // 4:2:0 with no due time, in BT.601 at full range.
        sent.send(LiveItem::Raw(LiveRaw {
            width: 6,
            height: 4,
            sampling: Sampling::Yuv420,
            y: vec![50; 24],
            cb: vec![128; 6],
            cr: vec![128; 6],
            matrix: frame::Matrix::Bt601,
            full_range: true,
            at: None,
        }))
        .expect("the player takes pictures");
        let shown = shown_of_width(6, "the picture with no due time");
        assert_eq!(shown.plane_size(1), (3, 2));
        assert_eq!(shown.colors.matrix, frame::Matrix::Bt601);
        assert!(shown.colors.full_range);
        // 4:2:2 due in 600 ms, in BT.709 at video range.
        let due = Instant::now() + Duration::from_millis(600);
        sent.send(LiveItem::Raw(LiveRaw {
            width: 8,
            height: 4,
            sampling: Sampling::Yuv422,
            y: vec![200; 32],
            cb: vec![100; 16],
            cr: vec![150; 16],
            matrix: frame::Matrix::Bt709,
            full_range: false,
            at: Some(due),
        }))
        .expect("the player takes pictures");
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            player.picture().is_some_and(|shown| shown.width == 6),
            "the picture due later showed before it was due"
        );
        let shown = shown_of_width(8, "the picture due later");
        assert!(
            Instant::now() + Duration::from_millis(50) >= due,
            "it showed early"
        );
        assert_eq!(shown.layout, frame::Layout::Planar8);
        assert_eq!(shown.plane_size(1), (4, 4));
        assert_eq!(shown.colors.matrix, frame::Matrix::Bt709);
        assert!(!shown.colors.full_range);
        assert_eq!(
            (
                shown.plane(0).0[0],
                shown.plane(1).0[0],
                shown.plane(2).0[0]
            ),
            (200, 100, 150)
        );
    }

    /// Coded live pictures show, their decoder opened as the source opens when it names their coding, else as the first comes, and those that come while it opens wait for it.
    #[test]
    fn coded_live_pictures_show_once_their_decoder_opens() {
        crate::init();
        let size = (320, 240);
        let Ok(mut coder) =
            crate::coded::LowDelay::open(crate::coded::Coding::Mjpeg, size, 30, 4_000_000)
        else {
            eprintln!("no JPEG encoder here to test with");
            return;
        };
        let mut grey = ffmpeg::frame::Video::new(ffmpeg::format::Pixel::YUV420P, size.0, size.1);
        for plane in 0..3 {
            grey.data_mut(plane)
                .fill(if plane == 0 { 200 } else { 128 });
        }
        let coded: Vec<Vec<u8>> = (0..10)
            .flat_map(|_| coder.code(&grey))
            .map(|(data, _)| data)
            .collect();
        assert_eq!(coded.len(), 10, "each picture codes at once");
        for named in [None, Some(LiveCodec::Mjpeg)] {
            let (sent, pictures) = mpsc::sync_channel(coded.len());
            let mut video =
                LiveVideo::new(Box::new(move |timeout| pictures.recv_timeout(timeout).ok()));
            if let Some(codec) = named {
                video = video.coded_as(codec);
            }
            let decoding = Arc::new(Mutex::new(None));
            let options = Options {
                live_video: Some(video),
                ..Options::default()
            };
            let player = Player::open(
                Source::Live {
                    id: "far".into(),
                    name: "Far".into(),
                },
                options,
                {
                    let decoding = decoding.clone();
                    move |event| {
                        if let Event::Decoding(device) = event {
                            *decoding.lock().unwrap() = Some(device);
                        }
                    }
                },
            );
            // All at once, as a burst that comes while the decoder opens.
            for data in &coded {
                sent.send(LiveItem::Coded(LivePicture {
                    codec: LiveCodec::Mjpeg,
                    data: data.clone(),
                    key: true,
                    at: None,
                }))
                .expect("the player takes pictures");
            }
            let started = Instant::now();
            let shown = loop {
                if let Some(shown) = player.picture() {
                    break shown;
                }
                assert!(
                    started.elapsed() < Duration::from_secs(10),
                    "named {named:?}: no picture showed"
                );
                std::thread::sleep(Duration::from_millis(5));
            };
            assert_eq!((shown.width, shown.height), size, "named {named:?}");
            assert!(
                decoding.lock().unwrap().is_some(),
                "named {named:?}: the player said what it decodes on"
            );
        }
    }

    /// A call's pictures go on showing as they change size, up to 4K.
    #[test]
    fn live_pictures_go_on_as_they_change_size() {
        use crate::call::{Candidate, CodedPicture, FULL_SIZE, PictureCoder, candidates};
        crate::init();
        let sizes = [
            (640, 352),
            FULL_SIZE,
            (1280, 720),
            (2560, 1440),
            (1920, 1072),
            (1072, 1920),
        ];
        let mut coders = candidates(None);
        coders.push(Candidate::Ffmpeg("libx264"));
        // Coded first, and smaller where the encoder takes no more.
        let mut coded = Vec::new();
        for size in sizes {
            let mut coder = PictureCoder::with(coders.clone(), 30, 15_000_000);
            coder.set_most(size);
            let mut frame =
                ffmpeg::frame::Video::new(ffmpeg::format::Pixel::YUV420P, size.0, size.1);
            let mut run = Vec::new();
            for number in 0..20u8 {
                for plane in 0..3 {
                    frame
                        .data_mut(plane)
                        .fill(if plane == 0 { 60 + number * 8 } else { 128 });
                }
                let time = Duration::from_millis(u64::from(number) * 33);
                run.extend(coder.code(&frame, time).unwrap_or_default());
            }
            run.extend(coder.finish());
            if let Some(first) = run.first() {
                let size = crate::ffi::h264_size(&first.data).expect("a size");
                coded.push((size, run));
            }
        }
        // 4K coded elsewhere, for encoders that don't take it, each picture after a delimiter.
        let full = include_bytes!("../tests/data/4k.h264");
        let mut starts: Vec<usize> = full
            .windows(5)
            .enumerate()
            .filter(|(_, unit)| *unit == [0, 0, 0, 1, 9])
            .map(|(at, _)| at)
            .collect();
        starts.push(full.len());
        let run = starts.windows(2).map(|ends| CodedPicture {
            time: Duration::ZERO,
            data: full[ends[0]..ends[1]].to_vec(),
            key: true,
        });
        coded.push((FULL_SIZE, run.collect()));
        let (sent, pictures) = mpsc::channel();
        let video = LiveVideo::new(Box::new(move |timeout| pictures.recv_timeout(timeout).ok()))
            .coded_as(LiveCodec::H264);
        let player = Player::open(
            Source::Live {
                id: "far".into(),
                name: "Far".into(),
            },
            Options {
                live_video: Some(video),
                ..Options::default()
            },
            |_| {},
        );
        for (size, run) in coded {
            let mut seen = 0;
            let mut look = || {
                seen += u32::from(
                    player
                        .picture()
                        .is_some_and(|picture| (picture.width, picture.height) == size),
                );
                seen
            };
            for picture in run {
                sent.send(LiveItem::Coded(LivePicture {
                    codec: LiveCodec::H264,
                    data: picture.data,
                    key: picture.key,
                    at: None,
                }))
                .expect("the player takes pictures");
                std::thread::sleep(Duration::from_millis(33));
                look();
            }
            let waited = Instant::now();
            while look() == 0 {
                assert!(
                    waited.elapsed() < Duration::from_secs(20),
                    "no picture of {size:?} showed"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            eprintln!("{size:?} showed");
        }
    }

    /// Writes a movie of `seconds` to `path`, 60 pictures a second with
    /// silent sound.
    fn write_movie(path: &Path, seconds: i64) {
        const PICTURES: i32 = 60;
        const RATE: i32 = 48_000;
        let mut output = ffmpeg::format::output(path).unwrap();

        let codec = ffmpeg::encoder::find(ffmpeg::codec::Id::MPEG4).unwrap();
        let mut video = ffmpeg::codec::Context::new_with_codec(codec)
            .encoder()
            .video()
            .unwrap();
        video.set_width(64);
        video.set_height(64);
        video.set_format(ffmpeg::format::Pixel::YUV420P);
        video.set_time_base((1, PICTURES));
        video.set_frame_rate(Some((PICTURES, 1)));
        let mut video = video.open().unwrap();
        output.add_stream(codec).unwrap().set_parameters(&video);

        let codec = ffmpeg::encoder::find(ffmpeg::codec::Id::PCM_S16LE).unwrap();
        let mut sound = ffmpeg::codec::Context::new_with_codec(codec)
            .encoder()
            .audio()
            .unwrap();
        let format = ffmpeg::format::Sample::I16(ffmpeg::format::sample::Type::Packed);
        sound.set_rate(RATE);
        sound.set_format(format);
        sound.set_channel_layout(ffmpeg::ChannelLayout::MONO);
        sound.set_time_base((1, RATE));
        let mut sound = sound.open().unwrap();
        output.add_stream(codec).unwrap().set_parameters(&sound);

        output.write_header().unwrap();
        let bases = [0, 1].map(|index| output.stream(index).unwrap().time_base());
        let mut packet = ffmpeg::Packet::empty();
        let samples = RATE / PICTURES;
        for number in 0..seconds * i64::from(PICTURES) {
            let mut picture = ffmpeg::frame::Video::new(ffmpeg::format::Pixel::YUV420P, 64, 64);
            for plane in 0..3 {
                picture.data_mut(plane).fill(128);
            }
            picture.set_pts(Some(number));
            video.send_frame(&picture).unwrap();
            while video.receive_packet(&mut packet).is_ok() {
                packet.set_stream(0);
                packet.rescale_ts((1, PICTURES), bases[0]);
                packet.write_interleaved(&mut output).unwrap();
            }
            let mut quiet =
                ffmpeg::frame::Audio::new(format, samples as usize, ffmpeg::ChannelLayout::MONO);
            quiet.set_rate(RATE as u32);
            quiet.data_mut(0).fill(0);
            quiet.set_pts(Some(number * i64::from(samples)));
            sound.send_frame(&quiet).unwrap();
            while sound.receive_packet(&mut packet).is_ok() {
                packet.set_stream(1);
                packet.rescale_ts((1, RATE), bases[1]);
                packet.write_interleaved(&mut output).unwrap();
            }
        }
        output.write_trailer().unwrap();
    }

    /// Plays a movie with `track` blank from `from` on, from `start`, and
    /// checks that playback moves.
    fn plays_with_blank(track: crate::edit::Track, from: f64, start: f64) {
        let folder = tempfile::tempdir().expect("a folder");
        let path = folder.path().join("movie.mkv");
        write_movie(&path, 6);
        let mut edit = Edit::whole(6.0);
        assert!(edit.replace_track(track, from, 6.0, Some(crate::edit::Feed::Blank)));
        let options = Options {
            hardware: false,
            muted: true,
            ..Options::default()
        };
        let player = Player::open(Source::File(path), options, |_| {});
        player.set_edit(Some(Arc::new(edit)), Duration::from_secs_f64(start));
        let until = Instant::now() + Duration::from_secs(10);
        while player.position().as_secs_f64() < start + 0.3 {
            assert!(
                Instant::now() < until,
                "{track:?} blank from {from} s, stuck: {:?}",
                player.status()
            );
            player.picture();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn an_edit_with_its_sound_silenced_plays() {
        plays_with_blank(crate::edit::Track::Sound, 0.0, 0.0);
    }

    #[test]
    fn an_edit_plays_from_inside_its_silent_end() {
        plays_with_blank(crate::edit::Track::Sound, 2.0, 3.0);
    }

    #[test]
    fn an_edit_with_its_picture_blanked_plays() {
        plays_with_blank(crate::edit::Track::Picture, 0.0, 0.0);
    }
}
