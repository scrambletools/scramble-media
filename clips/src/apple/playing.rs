use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use dispatch2::{MainThreadBound, run_on_main};
use objc2::AnyThread;
use objc2::rc::Retained;
use objc2_av_foundation::{
    AVPlayer, AVPlayerItem, AVPlayerItemDidPlayToEndTimeNotification,
    AVPlayerItemFailedToPlayToEndTimeNotification, AVPlayerItemStatus, AVPlayerItemVideoOutput,
};
use objc2_foundation::{NSNotification, NSNotificationCenter, NSObjectProtocol};

use super::pixels;
use super::studio::{Held, look};
use crate::{Frames, Result, fitted};

unsafe extern "C" {
    safe fn mach_absolute_time() -> u64;
}

type Watch = Retained<objc2::runtime::ProtocolObject<dyn NSObjectProtocol>>;

/// What is shared with the thread that takes the pictures.
struct Shared {
    item: Retained<AVPlayerItem>,
    output: Retained<AVPlayerItemVideoOutput>,
    /// The size of the pictures as they come, and the quarters by which they are turned to stand upright.
    pictures: Option<((u32, u32), u8)>,
}

// SAFETY: a player's state and its output's pictures may be asked for from any thread.
unsafe impl Send for Shared {}

impl Shared {
    fn has_failed(&self) -> bool {
        // SAFETY: it only reads.
        unsafe { self.item.status() == AVPlayerItemStatus::Failed }
    }

    fn picture(&self) -> Option<crate::Picture> {
        let (size, quarters) = self.pictures?;
        // SAFETY: the time is the output's own.
        let buffer = unsafe {
            let now = self
                .output
                .itemTimeForMachAbsoluteTime(mach_absolute_time() as i64);
            if !self.output.hasNewPixelBufferForItemTime(now) {
                return None;
            }
            self.output
                .copyPixelBufferForItemTime_itemTimeForDisplay(now, std::ptr::null_mut())?
        };
        pixels::picture(&buffer, size, quarters, false)
    }
}

pub struct Playing {
    player: MainThreadBound<Retained<AVPlayer>>,
    watches: MainThreadBound<Vec<Watch>>,
    pictures: Arc<Frames>,
    is_over: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

struct Handed(Held);

// SAFETY: a loaded clip may be used from any thread, one at a time.
unsafe impl Send for Handed {}

impl Playing {
    pub fn start(clip: &str, side: u32) -> Result<Self> {
        let held = Handed(look(clip)?);
        #[cfg(target_os = "ios")]
        be_heard();
        let is_over = Arc::new(AtomicBool::new(false));
        let ended = is_over.clone();
        let (player, watches, shared) = run_on_main(move |main| {
            let held = held;
            let Held {
                asset, pictures, ..
            } = held.0;
            // SAFETY: this is the main thread, and the blocks may be called from any.
            unsafe {
                let pictures = pictures.map(|track| {
                    let (size, placed) = (track.naturalSize(), track.preferredTransform());
                    let quarters =
                        (placed.b.atan2(placed.a) / std::f64::consts::FRAC_PI_2).round() as i32;
                    (
                        fitted((size.width as u32, size.height as u32), side),
                        quarters.rem_euclid(4) as u8,
                    )
                });
                let item = AVPlayerItem::playerItemWithAsset(&asset, main);
                let output = AVPlayerItemVideoOutput::initWithPixelBufferAttributes(
                    AVPlayerItemVideoOutput::alloc(),
                    Some(&pixels::wanted(pictures.map(|(size, _)| size))),
                );
                if pictures.is_some() {
                    item.addOutput(&output);
                }
                let endings = [
                    AVPlayerItemDidPlayToEndTimeNotification,
                    AVPlayerItemFailedToPlayToEndTimeNotification,
                ];
                let watches = endings.map(|name| {
                    let ended = ended.clone();
                    let end = block2::RcBlock::new(move |_: std::ptr::NonNull<NSNotification>| {
                        ended.store(true, Ordering::Relaxed)
                    });
                    NSNotificationCenter::defaultCenter()
                        .addObserverForName_object_queue_usingBlock(
                            Some(name),
                            Some(&item),
                            None,
                            &end,
                        )
                });
                let player = AVPlayer::playerWithPlayerItem(Some(&item), main);
                player.play();
                (
                    MainThreadBound::new(player, main),
                    MainThreadBound::new(watches.to_vec(), main),
                    Shared {
                        item,
                        output,
                        pictures,
                    },
                )
            }
        });
        let pictures = Arc::new(Frames::default());
        let (given, ended) = (pictures.clone(), is_over.clone());
        let thread = std::thread::spawn(move || {
            while !given.has_ended() && !ended.load(Ordering::Relaxed) && !shared.has_failed() {
                match shared.picture() {
                    Some(picture) => given.give(picture),
                    None => std::thread::sleep(Duration::from_millis(4)),
                }
            }
            ended.store(true, Ordering::Relaxed);
            given.end();
        });
        Ok(Self {
            player,
            watches,
            pictures,
            is_over,
            thread: Some(thread),
        })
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
        // SAFETY: this is the main thread, and each watch is the center's own.
        self.player.get_on_main(|player| unsafe { player.pause() });
        self.watches.get_on_main(|watches| {
            for watch in watches {
                unsafe { NSNotificationCenter::defaultCenter().removeObserver(watch.as_ref()) };
            }
        });
    }
}

/// Other apps' sound goes on.
#[cfg(target_os = "ios")]
fn be_heard() {
    use objc2_avf_audio::{
        AVAudioSession, AVAudioSessionCategoryOptions, AVAudioSessionCategoryPlayback,
    };
    // SAFETY: the category is one of the system's.
    unsafe {
        let session = AVAudioSession::sharedInstance();
        if let Some(category) = AVAudioSessionCategoryPlayback {
            let _ = session.setCategory_withOptions_error(
                category,
                AVAudioSessionCategoryOptions::MixWithOthers,
            );
        }
        let _ = session.setActive_error(true);
    }
}
