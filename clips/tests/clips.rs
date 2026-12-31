mod shared;

fn say(text: &str) {
    println!("{text}");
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
    let tests: Vec<_> = shared::ALL
        .into_iter()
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
