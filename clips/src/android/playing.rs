use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::thread::JoinHandle;
use std::time::Duration;

use jni::JNIEnv;
use jni::objects::{JObject, JValue};

use super::gl::{Drawing, Screen};
use super::java::{self, Java};
use crate::{Frames, Result, failed, fitted};

/// Android's own player. Its pictures come in whatever form the device's decoder makes, which only the graphics chip reads.
pub struct Playing {
    pictures: Arc<Frames>,
    is_over: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Playing {
    pub fn start(clip: &str, side: u32) -> Result<Self> {
        let (_, size) = super::film::look(clip)?;
        let size = size.map(|size| fitted(size, side));
        let (pictures, is_over) = (
            Arc::new(Frames::default()),
            Arc::new(AtomicBool::new(false)),
        );
        let (started, starts) = channel();
        let (clip, given, ended) = (clip.to_owned(), pictures.clone(), is_over.clone());
        let thread = std::thread::spawn(move || {
            java::with(|env, context| play(env, context, &clip, size, &given, &started));
            ended.store(true, Ordering::Relaxed);
            given.end();
        });
        let playing = Self {
            pictures,
            is_over,
            thread: Some(thread),
        };
        match starts.recv() {
            Ok(()) => Ok(playing),
            Err(_) => Err(failed("that is not sound or video that can be played")),
        }
    }

    pub fn goes_on(&mut self) -> bool {
        !self.is_over.load(Ordering::Relaxed)
    }

    pub fn pictures(&self) -> Arc<Frames> {
        self.pictures.clone()
    }
}

impl Drop for Playing {
    fn drop(&mut self) {
        self.pictures.end();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn play(
    env: &mut JNIEnv,
    context: &JObject,
    clip: &str,
    size: Option<(u32, u32)>,
    pictures: &Frames,
    started: &Sender<()>,
) -> Java<()> {
    let mut shown = size.and_then(|size| {
        let shape = (size.0 as i32, size.1 as i32);
        let drawing = Drawing::aside(shape)?;
        let screen = Screen::new(drawing.texture, shape)?;
        Some(Shown {
            screen,
            drawing,
            size,
        })
    });
    let player = env.new_object("android/media/MediaPlayer", "()V", &[])?;
    let result = run(
        env,
        context,
        clip,
        &player,
        shown.as_mut(),
        pictures,
        started,
    );
    if env.exception_check()? {
        env.exception_clear()?;
    }
    env.call_method(&player, "release", "()V", &[])?;
    result
}

struct Shown {
    screen: Screen,
    drawing: Drawing,
    size: (u32, u32),
}

fn run(
    env: &mut JNIEnv,
    context: &JObject,
    clip: &str,
    player: &JObject,
    mut shown: Option<&mut Shown>,
    pictures: &Frames,
    started: &Sender<()>,
) -> Java<()> {
    if clip.starts_with("content://") {
        let address = java::uri(env, clip)?;
        let from = [JValue::from(context), JValue::from(&address)];
        env.call_method(
            player,
            "setDataSource",
            "(Landroid/content/Context;Landroid/net/Uri;)V",
            &from,
        )?;
    } else {
        let from = env.new_string(clip)?;
        env.call_method(
            player,
            "setDataSource",
            "(Ljava/lang/String;)V",
            &[JValue::from(&from)],
        )?;
    }
    if let Some(shown) = &shown {
        let surface = env.new_object(
            "android/view/Surface",
            "(Landroid/graphics/SurfaceTexture;)V",
            &[JValue::from(&*shown.screen.java)],
        )?;
        env.call_method(
            player,
            "setSurface",
            "(Landroid/view/Surface;)V",
            &[JValue::from(&surface)],
        )?;
    }
    env.call_method(player, "prepare", "()V", &[])?;
    env.call_method(player, "start", "()V", &[])?;
    let _ = started.send(());

    loop {
        let goes_on =
            env.call_method(player, "isPlaying", "()Z", &[])?.z()? && !pictures.has_ended();
        if let Some(shown) = &mut shown
            && let Some(placing) = shown.screen.next()
        {
            pictures.give(shown.drawing.read(&placing, shown.size));
        }
        if !goes_on {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(8));
    }
}
