//! Plays the microphone back a moment later, as a call's other side would
//! hear it and play it: coded as Opus, through the jitter buffer, out of
//! the speaker. With the echo canceller on, what the speaker plays is
//! taken out of what the microphone hears, so the sound is heard once;
//! with `--no-cleaning`, the microphone hears the speaker again and the
//! echo goes round and round. Ends after the seconds given, 20 by default.
//!
//! cargo run --release --example call_echo -- [--no-cleaning]
//! [--delay <milliseconds>] [--volume <0 to 1>] [--microphone <device
//! id>] [--speaker <device id>] [seconds]

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use scramble_media::call::{CodedSound, Hearing, Speaking};

fn main() {
    let mut arguments = std::env::args().skip(1).peekable();
    let mut cleaning = true;
    let mut delay = Duration::from_millis(600);
    let mut microphone = None;
    let mut speaker = None;
    let mut volume = 0.8f32;
    while let Some(option) = arguments.next_if(|argument| argument.starts_with("--")) {
        match option.as_str() {
            "--no-cleaning" => cleaning = false,
            "--delay" => {
                delay = arguments
                    .next()
                    .and_then(|value| value.parse().ok())
                    .map_or(delay, Duration::from_millis);
            }
            "--volume" => {
                volume = arguments
                    .next()
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(volume);
            }
            "--microphone" => microphone = arguments.next(),
            "--speaker" => speaker = arguments.next(),
            other => {
                eprintln!("unknown option {other}");
                std::process::exit(2);
            }
        }
    }
    let seconds = arguments
        .next()
        .and_then(|value| value.parse().ok())
        .unwrap_or(20);
    let hearing = Hearing::start(speaker, volume, false);
    let far = cleaning.then(|| hearing.far_end());
    // Frames wait here for `delay` before the other side hears them.
    let waiting = Arc::new((
        Mutex::new(VecDeque::<(Instant, CodedSound)>::new()),
        Condvar::new(),
    ));
    let start = Instant::now();
    let speaking = {
        let waiting = waiting.clone();
        Speaking::start(microphone.as_deref(), start, (false, far), move |frame| {
            let (queue, arrived) = &*waiting;
            queue
                .lock()
                .unwrap()
                .push_back((Instant::now() + delay, frame));
            arrived.notify_one();
        })
        .unwrap_or_else(|error| {
            eprintln!("no microphone: {error}");
            std::process::exit(1);
        })
    };
    println!(
        "{} back after {} ms, {}, for {seconds} s",
        speaking.microphone().name(),
        delay.as_millis(),
        if cleaning {
            "its echo taken out"
        } else {
            "with no echo canceller"
        }
    );
    let end = start + Duration::from_secs(seconds);
    let (queue, arrived) = &*waiting;
    let mut frames = queue.lock().unwrap();
    while Instant::now() < end {
        while frames
            .front()
            .is_some_and(|(due, _)| *due <= Instant::now())
        {
            if let Some((_, frame)) = frames.pop_front() {
                hearing.heard(frame.time, frame.data);
            }
        }
        frames = arrived
            .wait_timeout(frames, Duration::from_millis(5))
            .unwrap()
            .0;
    }
    drop(frames);
    drop(speaking);
    println!(
        "the jitter buffer waited {} ms",
        hearing.delay().as_millis()
    );
}
