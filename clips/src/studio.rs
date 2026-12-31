use std::path::Path;
use std::sync::Arc;

use crate::system::studio::{self as system, Playing, Recording};
use crate::{Details, Error, Frames, Picture, Result, Settings, failed};

/// Records or plays, one thing at a time.
#[derive(Default)]
pub struct Studio {
    settings: Settings,
    recording: Option<Recording>,
    playing: Option<Playing>,
}

/// The pictures of what is recorded or played. Waiting for them doesn't hold the [`Studio`].
pub struct Pictures(Arc<Frames>);

impl Pictures {
    /// The next picture nobody has taken, waiting up to a second for it.
    pub fn next(&self) -> Option<Picture> {
        self.0.take()
    }
}

impl Studio {
    pub fn new(settings: Settings) -> Self {
        Self {
            settings,
            ..Self::default()
        }
    }

    /// Records the camera with the microphone into an MP4 file.
    pub fn film(&mut self, front: bool, file: &Path) -> Result<()> {
        self.stop();
        self.recording = Some(Recording::film(front, file, self.settings)?);
        Ok(())
    }

    /// Records the microphone into an M4A file.
    pub fn listen(&mut self, file: &Path) -> Result<()> {
        self.stop();
        self.recording = Some(Recording::sound(file, self.settings)?);
        Ok(())
    }

    /// Records the pictures given to [`Self::add`] into an MP4 file, also with the microphone if asked.
    pub fn draw(&mut self, size: (u32, u32), sound: bool, file: &Path) -> Result<()> {
        self.stop();
        self.recording = Some(Recording::drawn(size, sound, file, self.settings)?);
        Ok(())
    }

    /// Each picture shows from now until the next one.
    pub fn add(&mut self, picture: Picture) -> Result<()> {
        self.recording()?.add(picture)
    }

    /// Whether there is a recording to [`Self::finish`], even if it has ended by itself.
    pub fn is_recording(&self) -> bool {
        self.recording.is_some()
    }

    /// The file is whole when this returns.
    pub fn finish(&mut self) -> Result<()> {
        self.recording()?;
        self.recording.take().map_or(Ok(()), Recording::finish)
    }

    /// Plays a file or an https address, with pictures no longer than `side`.
    pub fn play(&mut self, clip: &str, side: u32) -> Result<()> {
        self.stop();
        self.playing = Some(Playing::start(clip, side)?);
        Ok(())
    }

    pub fn is_playing(&mut self) -> bool {
        if self
            .playing
            .as_mut()
            .is_some_and(|playing| !playing.goes_on())
        {
            self.playing = None;
        }
        self.playing.is_some()
    }

    pub fn pictures(&mut self) -> Option<Pictures> {
        if let Some(recording) = &self.recording {
            return Some(Pictures(recording.pictures()));
        }
        self.is_playing();
        let playing = self.playing.as_ref()?;
        Some(Pictures(playing.pictures()))
    }

    /// Stops playing, or gives up a recording.
    pub fn stop(&mut self) {
        self.playing = None;
        self.recording = None;
    }

    fn recording(&mut self) -> Result<&mut Recording> {
        self.recording
            .as_mut()
            .ok_or_else(|| failed("nothing is recording"))
    }
}

/// Whether [`Studio::draw`] can record pictures of this size.
pub fn video_fits(size: (u32, u32)) -> bool {
    system::fits(size)
}

/// Puts videos of one size after each other, without coding them again.
pub fn join_clips(clips: &[impl AsRef<Path>], into: &Path) -> Result<()> {
    let clips: Vec<&Path> = clips.iter().map(AsRef::as_ref).collect();
    if clips.is_empty() {
        return Err(Error::Different);
    }
    system::join(&clips, into)
}

/// What a file or an https address holds. One that can't be played is an error.
pub fn clip_details(clip: &str) -> Result<Details> {
    system::details(clip)
}
