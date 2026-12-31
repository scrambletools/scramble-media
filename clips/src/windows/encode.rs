use super::studio::whole;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};
use windows::Media::Capture::{
    MediaCapture, MediaCaptureInitializationSettings, StreamingCaptureMode,
};
use windows::Media::MediaProperties::{
    AudioEncodingProperties, AudioEncodingQuality, MediaEncodingProfile,
};
use windows::Storage::Streams::{DataReader, InMemoryRandomAccessStream};
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Media::MediaFoundation::*;
use windows::core::{Error, HSTRING, Result};

use crate::{Picture, bit_rate};

/// What `join` fails with where the clips differ.
pub(super) const DIFFERENT: &str = "different";

const RATE: u32 = 44_100;
const SECOND: i64 = 10_000_000;
const SHORTEST: i64 = SECOND / 1000;
const LAST: i64 = SECOND / 30;

fn units(time: Duration) -> i64 {
    (time.as_nanos() / 100) as i64
}

fn pair(high: u32, low: u32) -> u64 {
    (u64::from(high) << 32) | u64::from(low)
}

fn media_type(kind: &windows::core::GUID, coding: &windows::core::GUID) -> Result<IMFMediaType> {
    unsafe {
        let made = MFCreateMediaType()?;
        made.SetGUID(&MF_MT_MAJOR_TYPE, kind)?;
        made.SetGUID(&MF_MT_SUBTYPE, coding)?;
        Ok(made)
    }
}

fn writer(file: &Path) -> Result<IMFSinkWriter> {
    unsafe {
        MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
        let mut settings = None;
        MFCreateAttributes(&mut settings, 2)?;
        let settings = settings.ok_or_else(|| Error::from(E_FAIL))?;
        settings.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
        settings.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)?;
        MFCreateSinkWriterFromURL(&whole(file)?, None, &settings)
    }
}

fn sample(length: usize, at: i64, lasts: i64, fill: impl FnOnce(&mut [u8])) -> Result<IMFSample> {
    unsafe {
        let buffer = MFCreateMemoryBuffer(length as u32)?;
        let mut start = std::ptr::null_mut();
        buffer.Lock(&mut start, None, None)?;
        fill(std::slice::from_raw_parts_mut(start, length));
        buffer.Unlock()?;
        buffer.SetCurrentLength(length as u32)?;
        let made = MFCreateSample()?;
        made.AddBuffer(&buffer)?;
        made.SetSampleTime(at)?;
        made.SetSampleDuration(lasts)?;
        Ok(made)
    }
}

struct Sound {
    microphone: MediaCapture,
    file: InMemoryRandomAccessStream,
    began: Instant,
}

impl Sound {
    fn start() -> Result<Self> {
        let microphone = MediaCapture::new()?;
        let settings = MediaCaptureInitializationSettings::new()?;
        settings.SetStreamingCaptureMode(StreamingCaptureMode::Audio)?;
        microphone.InitializeWithSettingsAsync(&settings)?.join()?;
        let format = MediaEncodingProfile::CreateWav(AudioEncodingQuality::High)?;
        format.SetAudio(&AudioEncodingProperties::CreatePcm(RATE, 1, 16)?)?;
        let file = InMemoryRandomAccessStream::new()?;
        microphone
            .StartRecordToStreamAsync(&format, &file)?
            .join()?;
        Ok(Self {
            microphone,
            file,
            began: Instant::now(),
        })
    }

    fn finish(self, from: Instant) -> Result<Vec<u8>> {
        self.microphone.StopRecordAsync()?.join()?;
        let _ = self.microphone.Close();
        let size = self.file.Size()? as u32;
        let reader = DataReader::CreateDataReader(&self.file.GetInputStreamAt(0)?)?;
        reader.LoadAsync(size)?.join()?;
        let mut bytes = vec![0; size as usize];
        reader.ReadBytes(&mut bytes)?;
        let early = (from.saturating_duration_since(self.began).as_secs_f64() * f64::from(RATE))
            as usize
            * 2;
        Ok(sound_in(&bytes)
            .and_then(|heard| heard.get(early..))
            .unwrap_or_default()
            .to_vec())
    }
}

struct Video {
    writer: IMFSinkWriter,
    pictures: u32,
    sound: Option<u32>,
}

impl Video {
    fn new((width, height): (u32, u32), sound: bool, file: &Path) -> Result<Self> {
        let writer = writer(file)?;
        unsafe {
            let written = media_type(&MFMediaType_Video, &MFVideoFormat_H264)?;
            written.SetUINT32(&MF_MT_AVG_BITRATE, bit_rate((width, height)))?;
            let given = media_type(&MFMediaType_Video, &MFVideoFormat_RGB32)?;
            given.SetUINT32(&MF_MT_DEFAULT_STRIDE, width * 4)?;
            for kind in [&written, &given] {
                kind.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                kind.SetUINT64(&MF_MT_FRAME_SIZE, pair(width, height))?;
                kind.SetUINT64(&MF_MT_FRAME_RATE, pair(30, 1))?;
                kind.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
            }
            let pictures = writer.AddStream(&written)?;
            writer.SetInputMediaType(pictures, &given, None)?;

            let sound = if sound {
                let written = media_type(&MFMediaType_Audio, &MFAudioFormat_AAC)?;
                written.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 12_000)?;
                let given = media_type(&MFMediaType_Audio, &MFAudioFormat_PCM)?;
                given.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 2)?;
                given.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, RATE * 2)?;
                for kind in [&written, &given] {
                    kind.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)?;
                    kind.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 1)?;
                    kind.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                }
                let stream = writer.AddStream(&written)?;
                writer.SetInputMediaType(stream, &given, None)?;
                Some(stream)
            } else {
                None
            };
            writer.BeginWriting()?;
            Ok(Self {
                writer,
                pictures,
                sound,
            })
        }
    }

    fn picture(&self, picture: &Picture, at: i64, lasts: i64) -> Result<()> {
        let sample = sample(picture.pixels.len(), at, lasts, |into| {
            for (to, from) in into
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(picture.pixels.as_chunks::<4>().0)
            {
                to.copy_from_slice(&[from[2], from[1], from[0], 255]);
            }
        })?;
        unsafe { self.writer.WriteSample(self.pictures, &sample) }
    }

    fn sound(&self, stream: u32, heard: &[u8], length: i64) -> Result<()> {
        let bytes = (length * i64::from(RATE) / SECOND) as usize * 2;
        for (part, some) in heard[..bytes.min(heard.len())]
            .chunks(RATE as usize / 5 * 2)
            .enumerate()
        {
            let lasts = some.len() as i64 / 2 * SECOND / i64::from(RATE);
            let sample = sample(some.len(), part as i64 * SECOND / 5, lasts, |into| {
                into.copy_from_slice(some)
            })?;
            unsafe { self.writer.WriteSample(stream, &sample)? };
        }
        Ok(())
    }
}

pub(super) fn fits(size: (u32, u32)) -> bool {
    static NUMBER: AtomicU32 = AtomicU32::new(0);
    let file = std::env::temp_dir().join(format!(
        "scramble-clips-{}-{}.mp4",
        std::process::id(),
        NUMBER.fetch_add(1, Ordering::Relaxed)
    ));
    let begun = Video::new(size, false, &file).is_ok();
    let _ = std::fs::remove_file(&file);
    begun
}

pub(super) fn record(
    size: (u32, u32),
    sound: bool,
    file: &Path,
    longest: Option<Duration>,
    given: Receiver<(Picture, Instant)>,
    started: &Sender<()>,
) -> Result<()> {
    let sound = if sound { Sound::start().ok() } else { None };
    let video = Video::new(size, sound.is_some(), file)?;
    let _ = started.send(());

    let Ok((mut shown, began)) = given.recv() else {
        return Err(Error::new(E_FAIL, "no pictures were given"));
    };
    let limit = longest.map_or(i64::MAX, units);
    let mut at = 0;
    for (next, when) in given {
        let then = units(when - began);
        if then >= limit {
            break;
        }
        if then < at + SHORTEST {
            continue;
        }
        video.picture(&shown, at, then - at)?;
        (shown, at) = (next, then);
    }
    video.picture(&shown, at, LAST)?;
    if let (Some(sound), Some(stream)) = (sound, video.sound) {
        video.sound(stream, &sound.finish(began)?, at + LAST)?;
    }
    unsafe { video.writer.Finalize() }
}

const FIRST_VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const FIRST_SOUND: u32 = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;

pub(super) fn join(clips: &[&Path], into: &Path) -> Result<()> {
    let writer = writer(into)?;
    let mut streams: Option<(u64, u32, Option<u32>)> = None;
    let mut offset = 0;
    for clip in clips {
        let clip: HSTRING = whole(clip)?;
        let open = || unsafe { MFCreateSourceReaderFromURL(&clip, None) };
        let reader = open()?;
        let pictures = unsafe { reader.GetNativeMediaType(FIRST_VIDEO, 0) }
            .map_err(|_| Error::new(E_FAIL, DIFFERENT))?;
        let sound = unsafe { reader.GetNativeMediaType(FIRST_SOUND, 0) }.ok();
        let size = unsafe { pictures.GetUINT64(&MF_MT_FRAME_SIZE)? };
        let (first_size, to_pictures, to_sound) = match streams {
            Some(streams) => streams,
            None => unsafe {
                let to_pictures = writer.AddStream(&pictures)?;
                writer.SetInputMediaType(to_pictures, &pictures, None)?;
                let to_sound = match &sound {
                    Some(sound) => {
                        let stream = writer.AddStream(sound)?;
                        writer.SetInputMediaType(stream, sound, None)?;
                        Some(stream)
                    }
                    None => None,
                };
                writer.BeginWriting()?;
                *streams.insert((size, to_pictures, to_sound))
            },
        };
        if size != first_size || sound.is_some() != to_sound.is_some() {
            return Err(Error::new(E_FAIL, DIFFERENT));
        }
        unsafe { reader.SetCurrentMediaType(FIRST_VIDEO, None, &pictures)? };
        let mut end = copy(&reader, FIRST_VIDEO, &writer, to_pictures, offset)?;
        if let (Some(sound), Some(to_sound)) = (&sound, to_sound) {
            let reader = open()?;
            unsafe {
                reader.SetStreamSelection(FIRST_VIDEO, false)?;
                reader.SetCurrentMediaType(FIRST_SOUND, None, sound)?;
            }
            end = end.max(copy(&reader, FIRST_SOUND, &writer, to_sound, offset)?);
        }
        offset = end;
    }
    unsafe { writer.Finalize() }
}

fn copy(
    reader: &IMFSourceReader,
    from: u32,
    writer: &IMFSinkWriter,
    to: u32,
    offset: i64,
) -> Result<i64> {
    let mut end = offset;
    loop {
        let (mut flags, mut next) = (0, None);
        unsafe { reader.ReadSample(from, 0, None, Some(&mut flags), None, Some(&mut next))? };
        if let Some(sample) = next {
            unsafe {
                let at = sample.GetSampleTime()? + offset;
                sample.SetSampleTime(at)?;
                if let Ok(decoded) = sample.GetUINT64(&MFSampleExtension_DecodeTimestamp) {
                    sample.SetUINT64(
                        &MFSampleExtension_DecodeTimestamp,
                        (decoded as i64 + offset) as u64,
                    )?;
                }
                end = end.max(at + sample.GetSampleDuration().unwrap_or(0));
                writer.WriteSample(to, &sample)?;
            }
        }
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            return Ok(end);
        }
    }
}

/// The samples in a WAV file, whose parts each have a name and a length in front.
fn sound_in(file: &[u8]) -> Option<&[u8]> {
    let mut rest = file.get(12..)?;
    loop {
        let (name, length) = (
            rest.get(..4)?,
            u32::from_le_bytes(rest.get(4..8)?.try_into().ok()?) as usize,
        );
        let part = rest.get(8..)?;
        if name == b"data" {
            return Some(&part[..length.min(part.len())]);
        }
        rest = part.get(length + length % 2..)?;
    }
}

#[cfg(test)]
mod tests {
    use super::sound_in;

    #[test]
    fn samples_are_found_behind_other_parts() {
        let part = |name: &[u8; 4], bytes: &[u8]| {
            let length = (bytes.len() as u32).to_le_bytes();
            [name.as_slice(), length.as_slice(), bytes].concat()
        };
        let file = [
            b"RIFF....WAVE".to_vec(),
            part(b"fmt ", &[1, 2]),
            part(b"data", &[3, 4]),
        ]
        .concat();
        assert_eq!(sound_in(&file), Some([3, 4].as_slice()));
        assert_eq!(sound_in(b"RIFF....WAVE"), None);
    }
}
