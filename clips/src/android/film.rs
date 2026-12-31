use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::Path;
use std::ptr::NonNull;

use ndk::media::media_format::MediaFormat;
use ndk_sys as ffi;

use super::java;
use crate::{Details, Error, Result, failed};

pub const SECOND: i64 = 1_000_000;
const KEY_PICTURE: u32 = 1;
const END: u32 = 4;

/// Coded sound or pictures for a time in millionths of a second.
pub struct Sample {
    pub bytes: Vec<u8>,
    pub time: i64,
    pub flags: u32,
}

struct Muxer(NonNull<ffi::AMediaMuxer>);

impl Muxer {
    fn new(file: &Path) -> Result<Self> {
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(file)
            .map_err(failed)?;
        // SAFETY: the muxer keeps a copy of the open file.
        let muxer = unsafe {
            ffi::AMediaMuxer_new(
                file.as_raw_fd(),
                ffi::OutputFormat::AMEDIAMUXER_OUTPUT_FORMAT_MPEG_4,
            )
        };
        NonNull::new(muxer)
            .map(Self)
            .ok_or_else(|| failed("the file cannot be written"))
    }

    fn add(&self, format: &MediaFormat) -> Result<usize> {
        // SAFETY: the muxer copies the format.
        let track = unsafe { ffi::AMediaMuxer_addTrack(self.0.as_ptr(), format.as_ptr()) };
        usize::try_from(track).map_err(|_| failed("the file cannot hold this"))
    }

    fn start(&self) -> Result<()> {
        // SAFETY: it's this one's own.
        done(unsafe { ffi::AMediaMuxer_start(self.0.as_ptr()) })
    }

    fn write(&self, track: usize, bytes: &[u8], time: i64, flags: u32) -> Result<()> {
        let info = ffi::AMediaCodecBufferInfo {
            offset: 0,
            size: bytes.len() as i32,
            presentationTimeUs: time,
            flags,
        };
        // SAFETY: the bytes are as many as the information says.
        done(unsafe {
            ffi::AMediaMuxer_writeSampleData(self.0.as_ptr(), track, bytes.as_ptr(), &info)
        })
    }

    /// The last picture or sound of the track lasts until `time`.
    fn finish(self, track: usize, time: i64) -> Result<()> {
        let _ = self.write(track, &[], time, END);
        // SAFETY: it's this one's own.
        done(unsafe { ffi::AMediaMuxer_stop(self.0.as_ptr()) })
    }
}

impl Drop for Muxer {
    fn drop(&mut self) {
        // SAFETY: it's this one's own.
        unsafe { ffi::AMediaMuxer_delete(self.0.as_ptr()) };
    }
}

fn done(status: ffi::media_status_t) -> Result<()> {
    match status {
        ffi::media_status_t::AMEDIA_OK => Ok(()),
        status => Err(failed(format!(
            "the file could not be written ({})",
            status.0
        ))),
    }
}

#[derive(Default)]
struct Track {
    format: Option<MediaFormat>,
    number: usize,
    waiting: Vec<Sample>,
}

/// A file as it is recorded. It starts once every track is known, at the first picture if there are any.
pub struct Film {
    muxer: Muxer,
    pictures: Option<Track>,
    sound: Option<Track>,
    began: Option<i64>,
    is_written: bool,
    longest: i64,
}

// SAFETY: a muxer and formats may be used from any thread, one at a time.
unsafe impl Send for Film {}

impl Film {
    pub fn new(file: &Path, pictures: bool, sound: bool, longest: i64) -> Result<Self> {
        Ok(Self {
            muxer: Muxer::new(file)?,
            pictures: pictures.then(Track::default),
            sound: sound.then(Track::default),
            began: None,
            is_written: false,
            longest,
        })
    }

    pub fn begin(&mut self, time: i64) {
        self.began.get_or_insert(time);
    }

    /// Whether it is as long at this time as it may become.
    pub fn is_full(&self, time: i64) -> bool {
        self.began.is_some_and(|began| time - began >= self.longest)
    }

    /// The end of a recording that ends at this time.
    pub fn end(&self, time: i64) -> i64 {
        self.began
            .map_or(time, |began| time.min(began.saturating_add(self.longest)))
    }

    pub fn without_sound(&mut self) {
        self.sound = None;
    }

    fn track(&mut self, pictures: bool) -> Option<&mut Track> {
        if pictures {
            self.pictures.as_mut()
        } else {
            self.sound.as_mut()
        }
    }

    pub fn format(&mut self, pictures: bool, format: MediaFormat) {
        if let Some(track) = self.track(pictures) {
            track.format = Some(format);
        }
    }

    pub fn write(&mut self, pictures: bool, sample: Sample) -> Result<()> {
        if self.pictures.is_none() {
            self.begin(sample.time);
        }
        if self.is_full(sample.time) {
            return Ok(());
        }
        if let Some(track) = self.track(pictures) {
            track.waiting.push(sample);
        }
        self.pass_on()
    }

    fn pass_on(&mut self) -> Result<()> {
        let Some(began) = self.began else {
            return Ok(());
        };
        let mut tracks: Vec<&mut Track> = [&mut self.pictures, &mut self.sound]
            .into_iter()
            .flatten()
            .collect();
        // The microphone hears a little before the first picture.
        for track in &mut tracks {
            track.waiting.retain(|sample| sample.time >= began);
        }
        if !self.is_written {
            if tracks.is_empty()
                || tracks
                    .iter()
                    .any(|track| track.format.is_none() || track.waiting.is_empty())
            {
                return Ok(());
            }
            for track in &mut tracks {
                if let Some(format) = &track.format {
                    track.number = self.muxer.add(format)?;
                }
            }
            self.muxer.start()?;
            self.is_written = true;
        }
        for track in tracks {
            for sample in track.waiting.drain(..) {
                self.muxer.write(
                    track.number,
                    &sample.bytes,
                    sample.time - began,
                    sample.flags,
                )?;
            }
        }
        Ok(())
    }

    pub fn finish(mut self, time: i64) -> Result<()> {
        self.pass_on()?;
        for track in [&mut self.pictures, &mut self.sound] {
            if !self.is_written
                && track
                    .as_ref()
                    .is_some_and(|track| track.format.is_none() || track.waiting.is_empty())
            {
                *track = None;
            }
        }
        self.pass_on()?;
        let (Some(began), true) = (self.began, self.is_written) else {
            return Err(failed("nothing was recorded"));
        };
        let track = self
            .pictures
            .as_ref()
            .or(self.sound.as_ref())
            .map_or(0, |track| track.number);
        let end = self.end(time);
        self.muxer.finish(track, (end - began).max(0))
    }
}

/// What a file or an address holds, one sample after the other.
struct Extractor {
    pointer: NonNull<ffi::AMediaExtractor>,
    bytes: u64,
}

impl Extractor {
    fn open(clip: &str) -> Result<Self> {
        // SAFETY: it needs nothing.
        let pointer =
            NonNull::new(unsafe { ffi::AMediaExtractor_new() }).ok_or(Error::Unavailable)?;
        let mut extractor = Self { pointer, bytes: 0 };
        let unplayable = || failed("that is not sound or video that can be played");
        let status = if clip.starts_with("https://") {
            let address = std::ffi::CString::new(clip).map_err(failed)?;
            // SAFETY: the address ends with a zero.
            unsafe { ffi::AMediaExtractor_setDataSource(pointer.as_ptr(), address.as_ptr()) }
        } else {
            let file = if clip.starts_with("content://") {
                // SAFETY: the open file was handed over.
                java::open(clip)
                    .map(|file| unsafe { File::from_raw_fd(file) })
                    .ok_or_else(unplayable)?
            } else {
                File::open(clip).map_err(failed)?
            };
            extractor.bytes = file.metadata().map_err(failed)?.len();
            let length = extractor.bytes as i64;
            // SAFETY: the extractor keeps a copy of the open file.
            unsafe {
                ffi::AMediaExtractor_setDataSourceFd(pointer.as_ptr(), file.as_raw_fd(), 0, length)
            }
        };
        if status == ffi::media_status_t::AMEDIA_OK {
            Ok(extractor)
        } else {
            Err(unplayable())
        }
    }

    /// The first track of a kind.
    fn format(&self, kind: &str) -> Option<(usize, MediaFormat)> {
        // SAFETY: a format is asked for only where there is a track, and is this one's own.
        unsafe {
            (0..ffi::AMediaExtractor_getTrackCount(self.pointer.as_ptr())).find_map(|number| {
                let format = NonNull::new(ffi::AMediaExtractor_getTrackFormat(
                    self.pointer.as_ptr(),
                    number,
                ))?;
                let mut format = MediaFormat::from_ptr(format);
                format
                    .str("mime")?
                    .starts_with(kind)
                    .then_some((number, format))
            })
        }
    }

    fn next(&self) -> Option<Sample> {
        // SAFETY: there is as much room as the extractor is told.
        unsafe {
            let pointer = self.pointer.as_ptr();
            let size = usize::try_from(ffi::AMediaExtractor_getSampleSize(pointer)).ok()?;
            let mut bytes = vec![0; size.max(1)];
            let read =
                ffi::AMediaExtractor_readSampleData(pointer, bytes.as_mut_ptr(), bytes.len());
            bytes.truncate(usize::try_from(read).ok()?);
            let flags = ffi::AMediaExtractor_getSampleFlags(pointer) & KEY_PICTURE;
            let sample = Sample {
                bytes,
                time: ffi::AMediaExtractor_getSampleTime(pointer),
                flags,
            };
            ffi::AMediaExtractor_advance(pointer);
            Some(sample)
        }
    }
}

impl Drop for Extractor {
    fn drop(&mut self) {
        // SAFETY: it's this one's own.
        unsafe { ffi::AMediaExtractor_delete(self.pointer.as_ptr()) };
    }
}

/// What a clip holds, and the size of its pictures when they stand upright.
pub fn look(clip: &str) -> Result<(Details, Option<(u32, u32)>)> {
    // An address is opened and closed through the Java machine.
    java::with(|_, _| Ok(look_at(clip))).unwrap_or(Err(Error::Unavailable))
}

fn look_at(clip: &str) -> Result<(Details, Option<(u32, u32)>)> {
    let held = Extractor::open(clip)?;
    let (pictures, sound) = (held.format("video/"), held.format("audio/"));
    if pictures.is_none() && sound.is_none() {
        return Err(failed("there is no sound or video in it"));
    }
    let length = |track: &Option<(usize, MediaFormat)>| {
        track.as_ref().map_or(0, |(_, format)| length(format))
    };
    let size = pictures.as_ref().and_then(|(_, format)| {
        let (width, height) = (format.i32("width")? as u32, format.i32("height")? as u32);
        let on_its_side = format.i32("rotation-degrees").unwrap_or(0) % 180 != 0;
        Some(if on_its_side {
            (height, width)
        } else {
            (width, height)
        })
    });
    let details = Details {
        seconds: length(&pictures).max(length(&sound)) as f32 / SECOND as f32,
        bytes: held.bytes,
        has_pictures: pictures.is_some(),
    };
    Ok((details, size))
}

fn length(format: &MediaFormat) -> i64 {
    format.i64("durationUs").unwrap_or(0)
}

fn alike(one: &MediaFormat, other: &MediaFormat) -> bool {
    [
        "width",
        "height",
        "rotation-degrees",
        "sample-rate",
        "channel-count",
    ]
    .iter()
    .all(|name| one.i32(name) == other.i32(name))
        && ["csd-0", "csd-1"]
            .iter()
            .all(|name| one.buffer(name) == other.buffer(name))
}

pub fn join(clips: &[&Path], into: &Path) -> Result<()> {
    let kinds = ["video/", "audio/"].map(|kind| {
        let open = |clip: &&Path| {
            let clip = Extractor::open(
                clip.to_str()
                    .ok_or_else(|| failed("a file's name can't be used"))?,
            )?;
            let format = clip.format(kind);
            if let Some((number, _)) = &format {
                // SAFETY: there is such a track.
                unsafe { ffi::AMediaExtractor_selectTrack(clip.pointer.as_ptr(), *number) };
            }
            Ok((clip, format.map(|(_, format)| format)))
        };
        clips.iter().map(open).collect::<Result<Vec<_>>>()
    });
    let [pictures, sounds] = kinds;
    let (pictures, sounds) = (pictures?, sounds?);
    let has_sound = sounds.iter().any(|(_, format)| format.is_some());
    let kinds = if has_sound {
        vec![&pictures, &sounds]
    } else {
        vec![&pictures]
    };
    for kind in &kinds {
        let first = kind[0].1.as_ref().ok_or(Error::Different)?;
        if !kind
            .iter()
            .all(|(_, format)| format.as_ref().is_some_and(|format| alike(first, format)))
        {
            return Err(Error::Different);
        }
    }

    let muxer = Muxer::new(into)?;
    let first = |kind: &Vec<(Extractor, Option<MediaFormat>)>| {
        kind[0].1.as_ref().map_or(Ok(0), |format| muxer.add(format))
    };
    let tracks = kinds
        .iter()
        .map(|kind| first(kind))
        .collect::<Result<Vec<_>>>()?;
    muxer.start()?;
    let mut end = 0;
    for number in 0..clips.len() {
        let long = pictures[number].1.as_ref().map_or(0, length);
        for (kind, &track) in kinds.iter().zip(&tracks) {
            while let Some(sample) = kind[number].0.next().filter(|sample| sample.time < long) {
                muxer.write(track, &sample.bytes, end + sample.time, sample.flags)?;
            }
        }
        end += long;
    }
    muxer.finish(tracks[0], end)
}
