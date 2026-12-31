use super::problem_of;
use crate::frames::{Frames, shrunk};
use std::sync::mpsc::Sender;
use std::time::Duration;
use windows::Devices::Enumeration::{DeviceClass, DeviceInformation, Panel};
use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Capture::Frames::{
    MediaFrameFormat, MediaFrameReader, MediaFrameSource, MediaFrameSourceKind,
};
use windows::Media::Capture::{
    MediaCapture, MediaCaptureInitializationSettings, MediaCaptureMemoryPreference,
    MediaCaptureSharingMode, StreamingCaptureMode,
};
use windows::Media::MediaProperties::MediaEncodingSubtypes;
use windows::Security::Authorization::AppCapabilityAccess::{
    AppCapability, AppCapabilityAccessStatus,
};
use windows::Storage::Streams::{Buffer, DataReader};
use windows::Win32::Foundation::E_FAIL;
use windows::core::{Error, HSTRING, Result};

use crate::Picture;

const LARGEST: u32 = 8192;

fn find(front: bool) -> Result<HSTRING> {
    let cameras = DeviceInformation::FindAllAsyncDeviceClass(DeviceClass::VideoCapture)?.join()?;
    let wanted = if front { Panel::Front } else { Panel::Back };
    let mut first = None;
    for camera in cameras {
        if camera.EnclosureLocation().and_then(|place| place.Panel()) == Ok(wanted) {
            return camera.Id();
        }
        first = first.or(Some(camera));
    }
    first.ok_or_else(|| Error::from(E_FAIL))?.Id()
}

pub(crate) fn open(front: bool, with: StreamingCaptureMode) -> Result<MediaCapture> {
    let settings = MediaCaptureInitializationSettings::new()?;
    settings.SetVideoDeviceId(&find(front)?)?;
    settings.SetStreamingCaptureMode(with)?;
    settings.SetMemoryPreference(MediaCaptureMemoryPreference::Cpu)?;
    let camera = MediaCapture::new()?;
    camera.InitializeWithSettingsAsync(&settings)?.join()?;
    Ok(camera)
}

fn shape_of(format: &MediaFrameFormat) -> (u32, u32) {
    let side = format
        .VideoFormat()
        .and_then(|video| Ok(video.Width()?.max(video.Height()?)))
        .unwrap_or(0);
    let rate = format
        .FrameRate()
        .and_then(|rate| Ok(rate.Numerator()? / rate.Denominator()?.max(1)))
        .unwrap_or(0);
    (side, rate)
}

fn colour_source(camera: &MediaCapture) -> Result<MediaFrameSource> {
    let mut sources = camera
        .FrameSources()?
        .into_iter()
        .filter_map(|entry| entry.Value().ok());
    let colour = |source: &MediaFrameSource| {
        source.Info().and_then(|info| info.SourceKind()) == Ok(MediaFrameSourceKind::Color)
    };
    sources.find(colour).ok_or_else(|| Error::from(E_FAIL))
}

fn nearest(source: &MediaFrameSource, side: u32) -> Result<Option<MediaFrameFormat>> {
    Ok(source.SupportedFormats()?.into_iter().min_by_key(|format| {
        let (longer, rate) = shape_of(format);
        (rate < 24, longer.abs_diff(side), rate.abs_diff(30))
    }))
}

pub fn largest(front: bool) -> Option<(u32, u32)> {
    let capability = AppCapability::Create(&HSTRING::from("webcam")).ok()?;
    if capability.CheckAccess().ok()? != AppCapabilityAccessStatus::Allowed {
        return None;
    }
    let look = || {
        let settings = MediaCaptureInitializationSettings::new()?;
        settings.SetVideoDeviceId(&find(front)?)?;
        settings.SetStreamingCaptureMode(StreamingCaptureMode::Video)?;
        settings.SetSharingMode(MediaCaptureSharingMode::SharedReadOnly)?;
        let camera = MediaCapture::new()?;
        camera.InitializeWithSettingsAsync(&settings)?.join()?;
        let format = nearest(&colour_source(&camera)?, LARGEST)?;
        let _ = camera.Close();
        let video = format.ok_or_else(|| Error::from(E_FAIL))?.VideoFormat()?;
        Ok::<_, Error>((video.Width()?, video.Height()?))
    };
    look().ok()
}

pub(crate) fn frames_of(camera: &MediaCapture, side: Option<u32>) -> Result<MediaFrameReader> {
    let source = colour_source(camera)?;
    if let Some(side) = side
        && let Some(format) = nearest(&source, side)?
    {
        let _ = source
            .SetFormatAsync(&format)
            .and_then(|setting| setting.join());
    }
    let reader = camera
        .CreateFrameReaderWithSubtypeAsync(&source, &MediaEncodingSubtypes::Bgra8()?)?
        .join()?;
    reader.StartAsync()?.join()?;
    Ok(reader)
}

pub(crate) fn newest(reader: &MediaFrameReader, last: &mut i64) -> Option<Picture> {
    let frame = reader.TryAcquireLatestFrame().ok()?;
    let time = frame
        .SystemRelativeTime()
        .and_then(|time| time.Value())
        .map_or(0, |time| time.Duration);
    if time == *last && time != 0 {
        return None;
    }
    *last = time;
    let picture = frame
        .VideoMediaFrame()
        .and_then(|frame| frame.SoftwareBitmap())
        .ok()?;
    let _ = frame.Close();
    pixels(&picture).ok()
}

pub(crate) fn pixels(picture: &SoftwareBitmap) -> Result<Picture> {
    let plain = SoftwareBitmap::ConvertWithAlpha(
        picture,
        BitmapPixelFormat::Rgba8,
        BitmapAlphaMode::Ignore,
    )?;
    let (width, height) = (plain.PixelWidth()? as u32, plain.PixelHeight()? as u32);
    let buffer = Buffer::Create(width * height * 4)?;
    plain.CopyToBuffer(&buffer)?;
    let mut bytes = vec![0; buffer.Length()? as usize];
    DataReader::FromBuffer(&buffer)?.ReadBytes(&mut bytes)?;
    for pixel in bytes.as_chunks_mut::<4>().0 {
        pixel[3] = 255;
    }
    Ok(Picture {
        width,
        height,
        pixels: bytes,
    })
}

pub fn run(front: bool, side: u32, frames: &Frames, started: &Sender<crate::Result<()>>) {
    let opened = open(front, StreamingCaptureMode::Video)
        .and_then(|camera| Ok((frames_of(&camera, Some(side))?, camera)));
    let (reader, camera) = match opened {
        Ok(opened) => opened,
        Err(problem) => {
            let _ = started.send(Err(problem_of(problem)));
            return;
        }
    };
    let _ = started.send(Ok(()));
    let mut last = 0;
    while !frames.has_ended() {
        match newest(&reader, &mut last) {
            Some(frame) => frames.give(shrunk(frame, side)),
            None => std::thread::sleep(Duration::from_millis(8)),
        }
    }
    let _ = reader.StopAsync().and_then(|stopping| stopping.join());
    let _ = reader.Close();
    let _ = camera.Close();
}
