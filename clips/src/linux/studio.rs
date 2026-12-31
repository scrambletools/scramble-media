use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use crate::{Camera, Details, Error, Frames, Picture, Result, Settings, bit_rate, failed, fitted};

const SOUND_WAIT: Duration = Duration::from_secs(3);
const FINISH_WAIT: Duration = Duration::from_secs(20);
const SOUND: [&str; 2] = ["pulse", "alsa"];

/// The arguments that end a recording by itself.
fn until(longest: Option<Duration>) -> Vec<String> {
    longest.map_or_else(Vec::new, |longest| {
        vec!["-t".into(), longest.as_secs_f64().to_string()]
    })
}

fn ffmpeg() -> Command {
    let mut command = Command::new("ffmpeg");
    command
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

/// Whether a moment of silence reaches the speakers this way.
fn heard(server: &str) -> bool {
    let mut command = ffmpeg();
    command.args([
        "-f",
        "s16le",
        "-ar",
        "48000",
        "-ac",
        "2",
        "-i",
        "/dev/zero",
        "-t",
        "0.05",
        "-f",
        server,
        "default",
    ]);
    command.status().is_ok_and(|status| status.success())
}

fn source(command: &mut Command, source: &str) {
    if source.starts_with("https://") {
        command.args([
            "-protocol_whitelist",
            "https,tls,tcp,httpproxy",
            "-i",
            source,
        ]);
    } else {
        command.args([
            "-protocol_whitelist",
            "file",
            "-i",
            &format!("file:{source}"),
        ]);
    }
}

fn ended(command: &mut Child) -> Result<()> {
    let give_up = Instant::now() + FINISH_WAIT;
    while Instant::now() < give_up {
        if !matches!(command.try_wait(), Ok(None)) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Err(failed("the recording never finished"))
}

/// As with Ctrl+C in a terminal, the command then finishes its file.
fn interrupt(command: u32) {
    // SAFETY: the number stays the command's until someone has waited for it.
    unsafe { libc::kill(command as i32, libc::SIGINT) };
}

fn kill(command: &mut Child) {
    let _ = command.kill();
    let _ = command.wait();
}

struct Sound {
    command: Child,
    file: PathBuf,
    began: Instant,
}

impl Sound {
    fn start(file: PathBuf, longest: Option<Duration>) -> Result<Self> {
        SOUND
            .into_iter()
            .find_map(|server| Self::through(server, &file, longest))
            .ok_or(Error::Unavailable)
    }

    fn through(server: &str, file: &Path, longest: Option<Duration>) -> Option<Self> {
        let mut command = ffmpeg();
        if server == "pulse" {
            // Otherwise the sound comes seconds at a time.
            command.args(["-fragment_size", "9600"]);
        }
        // The server's own times waver at first, so samples count the time.
        command
            .args(["-f", server, "-i", "default", "-map", "0:a"])
            .args(until(longest));
        command
            .args(["-af", "asetpts=N/SR/TB", "-c:a", "aac"])
            .arg(file);
        // This copy tells when the recording began, and ends the command when nobody takes it.
        command.args(["-map", "0:a"]).args(until(longest)).args([
            "-ac",
            "1",
            "-ar",
            "8000",
            "-f",
            "u8",
            "-flush_packets",
            "1",
            "pipe:1",
        ]);
        let mut command = command.stdout(Stdio::piped()).spawn().ok()?;
        let mut copy = command.stdout.take()?;
        let (began, beginning) = channel();
        std::thread::spawn(move || {
            let mut some = [0; 4096];
            while let Ok(count @ 1..) = copy.read(&mut some) {
                let _ = began.send(Instant::now() - Duration::from_secs_f32(count as f32 / 8000.0));
            }
        });
        match beginning.recv_timeout(SOUND_WAIT) {
            Ok(began) => Some(Self {
                command,
                file: file.to_path_buf(),
                began,
            }),
            Err(_) => {
                kill(&mut command);
                None
            }
        }
    }

    fn finish(&mut self) -> Result<()> {
        interrupt(self.command.id());
        ended(&mut self.command)
    }
}

struct Pictures {
    command: Child,
    file: PathBuf,
    began: Instant,
    input: Option<ChildStdin>,
    feeding: Option<std::thread::JoinHandle<()>>,
}

impl Pictures {
    fn start(size: (u32, u32), file: PathBuf, longest: Option<Duration>) -> Result<Self> {
        let encoder = encoder()?;
        let mut command = ffmpeg();
        let rate = bit_rate(size).to_string();
        let size = format!("{}x{}", size.0, size.1);
        command.args([
            "-use_wallclock_as_timestamps",
            "1",
            "-framerate",
            "60",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "-s",
            &size,
            "-i",
            "pipe:0",
        ]);
        command
            .args(until(longest))
            .args(["-c:v", encoder, "-b:v", &rate, "-pix_fmt", "yuv420p"]);
        if encoder == "libx264" {
            command.args(["-preset", "veryfast"]);
        }
        command
            .args([
                "-vf",
                "crop=trunc(iw/2)*2:trunc(ih/2)*2",
                "-fps_mode",
                "vfr",
            ])
            .arg(&file);
        let mut command = command
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|_| Error::Unavailable)?;
        let Some(input) = command.stdin.take() else {
            return Err(Error::Unavailable);
        };
        Ok(Self {
            command,
            file,
            began: Instant::now(),
            input: Some(input),
            feeding: None,
        })
    }

    /// The sound ends with the camera.
    fn of_camera(
        camera: Camera,
        first: Picture,
        sound: Option<u32>,
        file: PathBuf,
        preview: Arc<Frames>,
        longest: Option<Duration>,
    ) -> Result<Self> {
        let mut pictures = Self::start((first.width, first.height), file, longest)?;
        let Some(mut input) = pictures.input.take() else {
            return Err(Error::Unavailable);
        };
        pictures.feeding = Some(std::thread::spawn(move || {
            let mut frame = Some(first);
            while !preview.has_ended() && (frame.is_some() || !camera.has_ended()) {
                if let Some(frame) = frame {
                    if input.write_all(&frame.pixels).is_err() {
                        break;
                    }
                    preview.give(frame);
                }
                frame = camera.picture();
            }
            if let Some(sound) = sound.filter(|_| !preview.has_ended()) {
                interrupt(sound);
            }
            preview.end();
        }));
        Ok(pictures)
    }

    fn finish(&mut self) -> Result<()> {
        self.input = None;
        self.feeding.take().map(|feeding| feeding.join());
        ended(&mut self.command)
    }
}

/// Sound and pictures go into files of their own, as one command waiting for both holds each up.
pub struct Recording {
    file: PathBuf,
    longest: Option<Duration>,
    sound: Option<Sound>,
    pictures: Option<Pictures>,
    drawn: Option<(u32, u32)>,
    preview: Arc<Frames>,
}

impl Recording {
    fn new(file: &Path, longest: Option<Duration>) -> Self {
        Self {
            file: file.to_path_buf(),
            longest,
            sound: None,
            pictures: None,
            drawn: None,
            preview: Arc::default(),
        }
    }

    pub fn sound(file: &Path, settings: Settings) -> Result<Self> {
        let mut recording = Self::new(file, settings.longest);
        recording.preview.end();
        recording.sound = Some(Sound::start(file.to_path_buf(), settings.longest)?);
        Ok(recording)
    }

    pub fn film(front: bool, file: &Path, settings: Settings) -> Result<Self> {
        let mut recording = Self::new(file, settings.longest);
        let camera = Camera::default();
        camera.start(front, settings.side)?;
        recording.hear();
        let first = (0..5)
            .find_map(|_| camera.picture())
            .ok_or(Error::Unavailable)?;
        let (into, preview) = (recording.part("pictures.mp4"), recording.preview.clone());
        recording.pictures = Some(Pictures::of_camera(
            camera,
            first,
            recording.sound.as_ref().map(|sound| sound.command.id()),
            into,
            preview,
            settings.longest,
        )?);
        Ok(recording)
    }

    pub fn drawn(size: (u32, u32), sound: bool, file: &Path, settings: Settings) -> Result<Self> {
        encoder()?;
        let mut recording = Self::new(file, settings.longest);
        recording.preview.end();
        recording.drawn = Some(size);
        if sound {
            recording.hear();
        }
        Ok(recording)
    }

    fn part(&self, end: &str) -> PathBuf {
        self.file.with_extension(end)
    }

    /// Pictures without sound are better than none.
    fn hear(&mut self) {
        self.sound = Sound::start(self.part("sound.m4a"), self.longest).ok();
    }

    pub fn add(&mut self, picture: Picture) -> Result<()> {
        let size = self
            .drawn
            .ok_or_else(|| failed("no pictures are asked for"))?;
        if (picture.width, picture.height) != size {
            return Err(failed("the picture has another size"));
        }
        let pictures = match &mut self.pictures {
            Some(pictures) => pictures,
            None => {
                let into = self.part("pictures.mp4");
                self.pictures
                    .insert(Pictures::start(size, into, self.longest)?)
            }
        };
        // The command ends by itself after the longest a recording may be.
        if pictures
            .input
            .as_mut()
            .is_some_and(|input| input.write_all(&picture.pixels).is_err())
        {
            pictures.input = None;
        }
        Ok(())
    }

    pub fn pictures(&self) -> Arc<Frames> {
        self.preview.clone()
    }

    pub fn finish(mut self) -> Result<()> {
        self.preview.end();
        if let Some(sound) = &mut self.sound {
            sound.finish()?;
        }
        if self.drawn.is_some() && self.pictures.is_none() {
            return Err(failed("no pictures were given"));
        }
        let Some(pictures) = &mut self.pictures else {
            return Ok(());
        };
        pictures.finish()?;
        let mut command = ffmpeg();
        command.arg("-i").arg(&pictures.file);
        if let Some(sound) = &self.sound {
            let early = pictures
                .began
                .saturating_duration_since(sound.began)
                .as_secs_f32();
            command
                .args(["-ss", &early.to_string(), "-i"])
                .arg(&sound.file)
                .args(["-map", "0:v", "-map", "1:a"]);
        }
        command
            .args(["-c", "copy", "-movflags", "+faststart"])
            .arg(&self.file);
        match command.status() {
            Ok(status) if status.success() => Ok(()),
            _ => Err(failed("nothing was recorded")),
        }
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.preview.end();
        if let Some(sound) = &mut self.sound {
            kill(&mut sound.command);
            if sound.file != self.file {
                let _ = std::fs::remove_file(&sound.file);
            }
        }
        if let Some(pictures) = &mut self.pictures {
            pictures.input = None;
            kill(&mut pictures.command);
            pictures.feeding.take().map(|feeding| feeding.join());
            let _ = std::fs::remove_file(&pictures.file);
        }
    }
}

fn encoder() -> Result<&'static str> {
    let listed = ffmpeg()
        .arg("-encoders")
        .stdout(Stdio::piped())
        .output()
        .map_err(|_| Error::Unavailable)?;
    let listed = String::from_utf8_lossy(&listed.stdout).into_owned();
    let has = |name: &&str| listed.split_whitespace().any(|word| word == *name);
    ["libx264", "libopenh264", "mpeg4"]
        .into_iter()
        .find(has)
        .ok_or_else(|| failed("no video encoder"))
}

pub fn fits((width, height): (u32, u32)) -> bool {
    encoder().is_ok_and(|encoder| encoder != "libopenh264" || width * height <= 4096 * 2304)
}

struct Held {
    details: Details,
    size: Option<(u32, u32)>,
    has_sound: bool,
}

fn look(clip: &str) -> Result<Held> {
    let mut command = Command::new("ffprobe");
    command.args([
        "-v",
        "error",
        "-show_entries",
        "stream=codec_type,width,height:stream_disposition=attached_pic:format=duration",
        "-of",
        "default=nw=0",
    ]);
    source(&mut command, clip);
    let answer = command
        .stdin(Stdio::null())
        .output()
        .map_err(|_| Error::Unavailable)?;
    if !answer.status.success() {
        return Err(failed("that is not sound or video that can be played"));
    }
    let bytes = std::fs::metadata(clip).map_or(0, |file| file.len());
    read_probe(&String::from_utf8_lossy(&answer.stdout), bytes)
        .ok_or_else(|| failed("there is no sound or video in it"))
}

fn read_probe(said: &str, bytes: u64) -> Option<Held> {
    let mut held = Held {
        details: Details {
            seconds: 0.0,
            bytes,
            has_pictures: false,
        },
        size: None,
        has_sound: false,
    };
    for part in said.split("[/") {
        let value = |name: &str| {
            part.lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
        };
        match value("codec_type") {
            Some("audio") => held.has_sound = true,
            // A song's cover is no video.
            Some("video")
                if value("DISPOSITION:attached_pic") != Some("1") && held.size.is_none() =>
            {
                held.size = Some((
                    value("width")?.parse().ok()?,
                    value("height")?.parse().ok()?,
                ));
                held.details.has_pictures = true;
            }
            _ => {}
        }
        if let Some(seconds) = value("duration").and_then(|seconds| seconds.parse().ok()) {
            held.details.seconds = seconds;
        }
    }
    (held.has_sound || held.details.has_pictures).then_some(held)
}

pub fn join(clips: &[&Path], into: &Path) -> Result<()> {
    let clips: Option<Vec<&str>> = clips.iter().map(|clip| clip.to_str()).collect();
    let clips = clips.ok_or_else(|| failed("a file's name can't be used"))?;
    let held = clips
        .iter()
        .map(|clip| look(clip))
        .collect::<Result<Vec<_>>>()?;
    if held.iter().any(|clip| {
        clip.size.is_none() || clip.size != held[0].size || clip.has_sound != held[0].has_sound
    }) {
        return Err(Error::Different);
    }
    let list = into.with_extension("txt");
    let lines: String = clips
        .iter()
        .map(|clip| format!("file 'file:{}'\n", clip.replace('\'', "'\\''")))
        .collect();
    std::fs::write(&list, lines).map_err(failed)?;
    let status = ffmpeg()
        .args(["-f", "concat", "-safe", "0", "-i"])
        .arg(&list)
        .args(["-c", "copy", "-movflags", "+faststart"])
        .arg(into)
        .status();
    let _ = std::fs::remove_file(&list);
    match status {
        Ok(status) if status.success() => Ok(()),
        _ => Err(failed("the clips could not be joined")),
    }
}

pub fn details(clip: &str) -> Result<Details> {
    look(clip).map(|held| held.details)
}

pub struct Playing {
    command: Child,
    pictures: Arc<Frames>,
}

impl Playing {
    pub fn start(clip: &str, side: u32) -> Result<Self> {
        let held = look(clip)?;
        let size = held.size.map(|size| fitted(size, side));
        let speakers = if held.has_sound {
            SOUND.into_iter().find(|server| heard(server))
        } else {
            None
        };
        if speakers.is_none() && size.is_none() {
            return Err(Error::Unavailable);
        }
        let mut command = ffmpeg();
        command.arg("-re");
        source(&mut command, clip);
        if let Some((width, height)) = size {
            command.args([
                "-map",
                "0:V:0",
                "-vf",
                &format!("scale={width}:{height}"),
                "-fps_mode",
                "vfr",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgba",
                "pipe:1",
            ]);
            command.stdout(Stdio::piped());
        }
        if let Some(server) = speakers {
            command.args(["-map", "0:a:0"]);
            if server == "pulse" {
                command.args(["-buffer_duration", "100"]);
            }
            command.args(["-f", server, "default"]);
            if size.is_none() {
                // With nobody left to take this, the sound ends as well.
                command
                    .args([
                        "-map", "0:a:0", "-ac", "1", "-ar", "8000", "-f", "u8", "pipe:1",
                    ])
                    .stdout(Stdio::piped());
            }
        }

        let mut child = command.spawn().map_err(|_| Error::Unavailable)?;
        let pictures = Arc::new(Frames::default());
        if let Some(mut output) = child.stdout.take() {
            let pictures = pictures.clone();
            std::thread::spawn(move || {
                let Some((width, height)) = size else {
                    let _ = std::io::copy(&mut output, &mut std::io::sink());
                    return;
                };
                loop {
                    let mut pixels = vec![0; (width * height * 4) as usize];
                    if output.read_exact(&mut pixels).is_err() {
                        break;
                    }
                    pictures.give(Picture {
                        width,
                        height,
                        pixels,
                    });
                }
            });
        }
        Ok(Self {
            command: child,
            pictures,
        })
    }

    pub fn goes_on(&mut self) -> bool {
        matches!(self.command.try_wait(), Ok(None))
    }

    pub fn pictures(&self) -> Arc<Frames> {
        self.pictures.clone()
    }
}

impl Drop for Playing {
    fn drop(&mut self) {
        let _ = self.command.kill();
        let _ = self.command.wait();
        self.pictures.end();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recording_ends_with_its_camera() {
        let file = std::env::temp_dir().join(format!("scramble-camera-{}.mp4", std::process::id()));
        let (seen, preview) = (Arc::new(Frames::default()), Arc::new(Frames::default()));
        let picture = Picture {
            width: 64,
            height: 48,
            pixels: vec![90; 64 * 48 * 4],
        };
        let mut sound = Command::new("sleep").arg("60").spawn().unwrap();
        let mut pictures = Pictures::of_camera(
            Camera::of(seen.clone()),
            picture.clone(),
            Some(sound.id()),
            file.clone(),
            preview.clone(),
            None,
        )
        .unwrap();
        for _ in 0..10 {
            seen.give(picture.clone());
            std::thread::sleep(Duration::from_millis(33));
        }
        assert!(!preview.has_ended());
        seen.end();
        assert!(!sound.wait().unwrap().success());
        ended(&mut pictures.command).unwrap();
        assert!(preview.has_ended() && details(&file.to_string_lossy()).unwrap().has_pictures);
        pictures.finish().unwrap();
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn a_song_with_a_cover_has_no_pictures() {
        let song = "[STREAM]\ncodec_type=audio\nDISPOSITION:attached_pic=0\n[/STREAM]\n[STREAM]\ncodec_type=video\nwidth=600\nheight=600\nDISPOSITION:attached_pic=1\n[/STREAM]\n[FORMAT]\nduration=12.500000\n[/FORMAT]\n";
        let held = read_probe(song, 7).unwrap();
        assert_eq!(
            held.details,
            Details {
                seconds: 12.5,
                bytes: 7,
                has_pictures: false
            }
        );
        assert!(held.has_sound && held.size.is_none());
        assert!(read_probe("[FORMAT]\nduration=N/A\n[/FORMAT]\n", 0).is_none());
    }
}
