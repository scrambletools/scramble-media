mod shared;

fn say(text: &str) {
    println!("{text}");
}

/// The main thread may be waiting for the one who stops playing.
#[cfg(target_os = "macos")]
fn stopping_waits_for_nobody() {
    use scramble_media_clips::{Picture, Studio};
    use std::time::{Duration, Instant};

    let file = std::env::temp_dir().join(format!("scramble-stopped-{}.mp4", std::process::id()));
    let mut studio = Studio::default();
    studio.draw((640, 480), false, &file).unwrap();
    for _ in 0..60 {
        let pixels = vec![200; 640 * 480 * 4];
        studio
            .add(Picture {
                width: 640,
                height: 480,
                pixels,
            })
            .unwrap();
        std::thread::sleep(Duration::from_millis(33));
    }
    studio.finish().unwrap();
    studio.play(&file.to_string_lossy(), 640).unwrap();
    assert!(studio.is_playing());
    let (stopped, stops) = std::sync::mpsc::channel::<()>();
    dispatch2::DispatchQueue::main().exec_async(move || {
        let _ = stops.recv_timeout(Duration::from_secs(10));
    });
    let began = Instant::now();
    studio.stop();
    let took = began.elapsed();
    drop(stopped);
    say(&format!("stopping took {took:?}"));
    assert!(took < Duration::from_secs(5));
    std::fs::remove_file(&file).unwrap();
}

/// A Mac plays from the main thread, so the tests leave it alone.
fn main() {
    let asked: Vec<String> = std::env::args().skip(1).collect();
    let measures = asked.iter().any(|word| word == "--include-ignored");
    let is_asked = |name: &str| {
        let mut words = asked
            .iter()
            .filter(|word| !word.starts_with('-'))
            .peekable();
        words.peek().is_none() || words.any(|word| name.contains(word.as_str()))
    };
    #[cfg(target_os = "macos")]
    let more: [(&str, fn()); 1] = [("stopping_waits_for_nobody", stopping_waits_for_nobody)];
    #[cfg(not(target_os = "macos"))]
    let more: [(&str, fn()); 0] = [];
    let tests: Vec<_> = shared::ALL
        .into_iter()
        .chain(more)
        .filter(|(name, _)| is_asked(name) && (measures || *name != "writing_takes"))
        .collect();
    let running = std::thread::spawn(move || {
        let failed = tests.iter().filter(|(name, run)| {
            let passed = std::panic::catch_unwind(run).is_ok();
            println!("test {name} ... {}", if passed { "ok" } else { "FAILED" });
            !passed
        });
        std::process::exit(i32::from(failed.count() > 0));
    });
    #[cfg(target_os = "macos")]
    {
        drop(running);
        dispatch2::dispatch_main();
    }
    #[cfg(not(target_os = "macos"))]
    let _ = running.join();
}
