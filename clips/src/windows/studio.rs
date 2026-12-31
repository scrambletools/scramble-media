use super::{camera, encode, problem_of};
use crate::frames::shrunk;
use crate::{Details, Frames, Picture, Settings, failed, fitted};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Foundation::{TypedEventHandler, Uri};
use windows::Graphics::DirectX::Direct3D11::IDirect3DSurface;
use windows::Graphics::Imaging::SoftwareBitmap;
use windows::Media::Capture::{
    MediaCapture, MediaCaptureInitializationSettings, StreamingCaptureMode,
};
use windows::Media::Core::MediaSource;
use windows::Media::MediaProperties::{
    AudioEncodingQuality, MediaEncodingProfile, VideoEncodingQuality,
};
use windows::Media::Playback::{MediaPlayer, MediaPlayerFailedEventArgs};
use windows::Storage::{CreationCollisionOption, StorageFile, StorageFolder};
use windows::Win32::Foundation::{E_ACCESSDENIED, HMODULE};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11CreateDevice,
    ID3D11Multithread,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGISurface;
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11SurfaceFromDXGISurface;
use windows::core::{AgileReference, HSTRING, IInspectable, Interface, Result};

const OPENS_IN: Duration = Duration::from_secs(20);

/// The path as Windows' runtime takes it: whole, and with backslashes alone.
pub(super) fn whole(path: &Path) -> Result<HSTRING> {
    let whole = std::path::absolute(path)?;
    Ok(HSTRING::from(whole.to_string_lossy().replace('/', "\\")))
}

pub struct Recording {
    preview: Arc<Frames>,
    recording: Option<std::thread::JoinHandle<Result<()>>>,
    drawn: Option<SyncSender<(Picture, Instant)>>,
    size: (u32, u32),
}

impl Recording {
    pub fn film(front: bool, file: &Path, settings: Settings) -> crate::Result<Self> {
        let file = file.to_path_buf();
        Self::run(
            move |shown, started| record(Some(front), &file, settings, shown, started),
            None,
        )
    }

    pub fn sound(file: &Path, settings: Settings) -> crate::Result<Self> {
        let file = file.to_path_buf();
        Self::run(
            move |shown, started| record(None, &file, settings, shown, started),
            None,
        )
    }

    pub fn drawn(
        size: (u32, u32),
        sound: bool,
        file: &Path,
        settings: Settings,
    ) -> crate::Result<Self> {
        let file = file.to_path_buf();
        let (drawn, given) = sync_channel(2);
        let mut recording = Self::run(
            move |_, started| encode::record(size, sound, &file, settings.longest, given, started),
            Some(drawn),
        )?;
        recording.size = size;
        Ok(recording)
    }

    pub fn add(&mut self, picture: Picture) -> crate::Result<()> {
        let drawn = self
            .drawn
            .as_ref()
            .ok_or_else(|| failed("no pictures are asked for"))?;
        if (picture.width, picture.height) != self.size {
            return Err(failed("the picture has another size"));
        }
        let _ = drawn.send((picture, Instant::now()));
        Ok(())
    }

    fn run(
        work: impl FnOnce(&Frames, &Sender<()>) -> Result<()> + Send + 'static,
        drawn: Option<SyncSender<(Picture, Instant)>>,
    ) -> crate::Result<Self> {
        let preview = Arc::new(Frames::default());
        let shown = preview.clone();
        let (started, starting) = channel();
        let recording = std::thread::spawn(move || {
            let result = work(&shown, &started);
            shown.end();
            result
        });
        if starting.recv().is_err() {
            let result = recording
                .join()
                .map_err(|_| failed("the recording did not start"))?;
            return Err(result
                .err()
                .map_or_else(|| failed("the recording did not start"), problem_of));
        }
        Ok(Self {
            preview,
            recording: Some(recording),
            drawn,
            size: (0, 0),
        })
    }

    pub fn pictures(&self) -> Arc<Frames> {
        self.preview.clone()
    }

    pub fn finish(mut self) -> crate::Result<()> {
        self.preview.end();
        self.drawn = None;
        let result = self.recording.take().map(|recording| recording.join());
        match result {
            Some(Ok(result)) => result.map_err(failed),
            _ => Err(failed("the recording did not end")),
        }
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.preview.end();
        self.drawn = None;
        if let Some(recording) = self.recording.take() {
            let _ = recording.join();
        }
    }
}

/// Records the camera at the front or the back with the microphone, or the microphone alone.
fn record(
    camera: Option<bool>,
    file: &Path,
    settings: Settings,
    preview: &Frames,
    started: &Sender<()>,
) -> Result<()> {
    let (capture, format) = if let Some(front) = camera {
        let capture =
            camera::open(front, StreamingCaptureMode::AudioAndVideo).or_else(|problem| {
                if problem.code() == E_ACCESSDENIED {
                    Err(problem)
                } else {
                    camera::open(front, StreamingCaptureMode::Video)
                }
            })?;
        (
            capture,
            MediaEncodingProfile::CreateMp4(VideoEncodingQuality::HD720p)?,
        )
    } else {
        let only = MediaCaptureInitializationSettings::new()?;
        only.SetStreamingCaptureMode(StreamingCaptureMode::Audio)?;
        let capture = MediaCapture::new()?;
        capture.InitializeWithSettingsAsync(&only)?.join()?;
        (
            capture,
            MediaEncodingProfile::CreateM4a(AudioEncodingQuality::Medium)?,
        )
    };
    let reader = if camera.is_some() {
        camera::frames_of(&capture, None).ok()
    } else {
        None
    };
    let folder =
        StorageFolder::GetFolderFromPathAsync(&whole(file.parent().unwrap_or(Path::new(".")))?)?
            .join()?;
    let name = HSTRING::from(
        file.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .as_ref(),
    );
    let file = folder
        .CreateFileAsync(&name, CreationCollisionOption::ReplaceExisting)?
        .join()?;
    capture
        .StartRecordToStorageFileAsync(&format, &file)?
        .join()?;
    let began = Instant::now();
    let goes_on = || {
        settings
            .longest
            .is_none_or(|longest| began.elapsed() < longest)
    };
    let _ = started.send(());

    let mut last = 0;
    while !preview.has_ended() && goes_on() {
        match reader
            .as_ref()
            .and_then(|reader| camera::newest(reader, &mut last))
        {
            Some(frame) => preview.give(shrunk(frame, settings.side)),
            None => std::thread::sleep(Duration::from_millis(8)),
        }
    }
    let result = capture.StopRecordAsync()?.join();
    if let Some(reader) = reader {
        let _ = reader.StopAsync().and_then(|stopping| stopping.join());
        let _ = reader.Close();
    }
    let _ = capture.Close();
    result
}

fn source(clip: &str) -> Result<MediaSource> {
    if clip.starts_with("https://") {
        return MediaSource::CreateFromUri(&Uri::CreateUri(&HSTRING::from(clip))?);
    }
    MediaSource::CreateFromStorageFile(
        &StorageFile::GetFileFromPathAsync(&whole(Path::new(clip))?)?.join()?,
    )
}

struct Opened {
    player: MediaPlayer,
    seconds: f32,
    size: Option<(u32, u32)>,
}

impl Opened {
    fn new(clip: &str) -> crate::Result<Self> {
        let (player, opening) =
            Self::begin(clip).map_err(|problem| match problem_of(problem.clone()) {
                crate::Error::Denied => crate::Error::Denied,
                _ => failed(problem),
            })?;
        match opening.recv_timeout(OPENS_IN) {
            Ok(None) => {}
            Ok(Some(why)) => return Err(failed(why)),
            Err(_) => return Err(failed("it took too long to open")),
        }
        let read = || -> Result<(f32, u32, u32)> {
            let session = player.PlaybackSession()?;
            let length = Duration::from(session.NaturalDuration()?);
            Ok((
                length.as_secs_f32(),
                session.NaturalVideoWidth()?,
                session.NaturalVideoHeight()?,
            ))
        };
        let (seconds, width, height) = read().map_err(failed)?;
        Ok(Self {
            player,
            seconds,
            size: (width > 0 && height > 0).then_some((width, height)),
        })
    }

    fn begin(clip: &str) -> Result<(MediaPlayer, Receiver<Option<String>>)> {
        let player = MediaPlayer::new()?;
        player.SetAutoPlay(false)?;
        player.CommandManager()?.SetIsEnabled(false)?;
        let (opened, opening) = channel();
        let broken = opened.clone();
        player.MediaOpened(&TypedEventHandler::<MediaPlayer, IInspectable>::new(
            move |_, _| {
                let _ = opened.send(None);
                Ok(())
            },
        ))?;
        player.MediaFailed(
            &TypedEventHandler::<MediaPlayer, MediaPlayerFailedEventArgs>::new(move |_, why| {
                let why = why
                    .as_ref()
                    .and_then(|why| why.ErrorMessage().ok())
                    .filter(|why| !why.is_empty());
                let _ = broken.send(Some(why.map_or_else(
                    || "that is not sound or video that can be played".to_string(),
                    |why| why.to_string(),
                )));
                Ok(())
            }),
        )?;
        player.SetIsVideoFrameServerEnabled(true)?;
        player.SetSource(&source(clip)?)?;
        Ok((player, opening))
    }
}

pub fn fits(size: (u32, u32)) -> bool {
    encode::fits(size)
}

pub fn join(clips: &[&Path], into: &Path) -> crate::Result<()> {
    encode::join(clips, into).map_err(|problem| match problem.message().as_str() {
        encode::DIFFERENT => crate::Error::Different,
        "" => failed(problem),
        why => failed(why),
    })
}

pub fn details(clip: &str) -> crate::Result<Details> {
    let opened = Opened::new(clip)?;
    let bytes = std::fs::metadata(clip).map_or(0, |file| file.len());
    let details = Details {
        seconds: opened.seconds,
        bytes,
        has_pictures: opened.size.is_some(),
    };
    let _ = opened.player.Close();
    Ok(details)
}

fn canvas((width, height): (u32, u32)) -> Result<IDirect3DSurface> {
    let mut device = None;
    for kind in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
        let made = unsafe {
            D3D11CreateDevice(
                None,
                kind,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
        };
        if made.is_ok() || kind == D3D_DRIVER_TYPE_WARP {
            made?;
            break;
        }
    }
    let device =
        device.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
    let _ = unsafe {
        device
            .cast::<ID3D11Multithread>()?
            .SetMultithreadProtected(true)
    };
    let wanted = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        ..Default::default()
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&wanted, None, Some(&mut texture))? };
    let texture =
        texture.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
    unsafe { CreateDirect3D11SurfaceFromDXGISurface(&texture.cast::<IDXGISurface>()?) }?.cast()
}

pub struct Playing {
    player: MediaPlayer,
    pictures: Arc<Frames>,
    over: Arc<AtomicBool>,
}

impl Playing {
    pub fn start(clip: &str, side: u32) -> crate::Result<Self> {
        let Opened { player, size, .. } = Opened::new(clip)?;
        let playing = Self {
            player,
            pictures: Arc::default(),
            over: Arc::default(),
        };
        playing
            .begin(size.map(|size| fitted(size, side)))
            .map_err(failed)?;
        Ok(playing)
    }

    fn begin(&self, size: Option<(u32, u32)>) -> Result<()> {
        if let Some(size) = size {
            let (surface, pictures) = (
                Mutex::new(AgileReference::new(&canvas(size)?)?),
                self.pictures.clone(),
            );
            self.player.VideoFrameAvailable(
                &TypedEventHandler::<MediaPlayer, IInspectable>::new(move |player, _| {
                    if let Some(player) = player.as_ref().filter(|_| !pictures.has_ended()) {
                        let surface = surface.lock().unwrap();
                        let surface = surface.resolve()?;
                        player.CopyFrameToVideoSurface(&surface)?;
                        pictures.give(camera::pixels(
                            &SoftwareBitmap::CreateCopyFromSurfaceAsync(&surface)?.join()?,
                        )?);
                    }
                    Ok(())
                }),
            )?;
        }
        let (ended, broken) = (self.over.clone(), self.over.clone());
        self.player
            .MediaEnded(&TypedEventHandler::<MediaPlayer, IInspectable>::new(
                move |_, _| {
                    ended.store(true, Ordering::Relaxed);
                    Ok(())
                },
            ))?;
        self.player.MediaFailed(
            &TypedEventHandler::<MediaPlayer, MediaPlayerFailedEventArgs>::new(move |_, _| {
                broken.store(true, Ordering::Relaxed);
                Ok(())
            }),
        )?;
        self.player.Play()
    }

    pub fn goes_on(&mut self) -> bool {
        !self.over.load(Ordering::Relaxed)
    }

    pub fn pictures(&self) -> Arc<Frames> {
        self.pictures.clone()
    }
}

impl Drop for Playing {
    fn drop(&mut self) {
        self.pictures.end();
        let _ = self.player.Pause();
        let _ = self.player.Close();
    }
}
