//! Ends a ring on the main thread as a call's sound starts, over and over, in an app in a simulator.
#![allow(unsafe_code)]

#[cfg(not(target_vendor = "apple"))]
fn main() {}

#[cfg(target_vendor = "apple")]
fn main() {
    phone::main();
}

#[cfg(target_vendor = "apple")]
mod phone {
    use std::ffi::c_void;
    #[cfg(target_os = "ios")]
    use std::ptr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use scramble_media::call::{Hearing, Speaking};
    use scramble_media::ring::{Ringer, Tone};

    #[cfg(target_os = "ios")]
    #[link(name = "UIKit", kind = "framework")]
    unsafe extern "C" {
        fn UIApplicationMain(
            count: i32,
            words: *const *const i8,
            principal: *const c_void,
            delegate: *const c_void,
        ) -> i32;
    }

    #[cfg(target_os = "macos")]
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRunLoopRun();
        static kCFRunLoopDefaultMode: *const c_void;
        fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, once: u8) -> i32;
    }

    unsafe extern "C" {
        static _dispatch_main_q: c_void;
        fn dispatch_sync_f(
            queue: *const c_void,
            context: *mut c_void,
            work: extern "C" fn(*mut c_void),
        );
    }

    fn on_main<T, F: FnOnce() -> T>(work: F) -> T {
        struct Job<T, F> {
            work: Option<F>,
            made: Option<T>,
        }
        extern "C" fn run<T, F: FnOnce() -> T>(job: *mut c_void) {
            let job = unsafe { &mut *job.cast::<Job<T, F>>() };
            job.made = Some((job.work.take().unwrap())());
        }
        let mut job = Job {
            work: Some(work),
            made: None,
        };
        unsafe {
            dispatch_sync_f(
                &raw const _dispatch_main_q,
                (&raw mut job).cast(),
                run::<T, F>,
            );
        }
        job.made.unwrap()
    }

    static BUSY: AtomicU64 = AtomicU64::new(0);
    static BEGAN: std::sync::Mutex<Option<(Instant, String)>> = std::sync::Mutex::new(None);

    fn timed<T>(what: String, work: impl FnOnce() -> T) -> T {
        let began = Instant::now();
        *BEGAN.lock().unwrap() = Some((began, what.clone()));
        let made = work();
        *BEGAN.lock().unwrap() = None;
        let took = began.elapsed();
        if took > Duration::from_millis(700) {
            println!("SLOW {what}: {took:?}");
        }
        made
    }

    struct Held<T>(T);
    unsafe impl<T> Send for Held<T> {}

    fn rounds() {
        let number = |name: &str, other: u64| {
            std::env::var(name)
                .ok()
                .and_then(|n| n.parse().ok())
                .unwrap_or(other)
        };
        let (count, most) = (number("ROUNDS", 200), number("GAP", 400));
        let mut seed = number("SEED", 7) | 1;
        let mut random = move |below: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % below.max(1)
        };
        std::thread::sleep(Duration::from_secs(2));
        let all = Instant::now();
        for round in 1..=count {
            let ringer = on_main(|| Ringer::start(None, 0.3, Tone::Chime));
            std::thread::sleep(Duration::from_millis(400 + random(600)));
            let gap = random(most);
            let heard = Arc::new(AtomicU64::new(0));
            let counting = heard.clone();
            let (sender, opened) = std::sync::mpsc::channel();
            let (hearing, ended) = on_main(|| {
                let hearing = Hearing::start(None, 0.3, false);
                let far = hearing.far_end();
                std::thread::spawn(move || {
                    let speaking =
                        Speaking::start(None, Instant::now(), (false, Some(far)), move |_| {
                            counting.fetch_add(1, Ordering::Relaxed);
                        });
                    let _ = sender.send(speaking.map(Held));
                });
                std::thread::sleep(Duration::from_millis(gap));
                let began = Instant::now();
                timed(format!("round {round}, gap {gap}: the ring"), || {
                    drop(ringer)
                });
                (Held(hearing), began.elapsed())
            });
            let speaking = opened.recv_timeout(Duration::from_secs(8));
            std::thread::sleep(Duration::from_millis(300 + random(400)));
            let said = match &speaking {
                Ok(Ok(_)) => "a microphone".to_owned(),
                Ok(Err(error)) => format!("no microphone: {error}"),
                Err(_) => "no answer".to_owned(),
            };
            println!(
                "round {round}, gap {gap}: ring ended in {ended:?}, {said}, {} frames",
                heard.load(Ordering::Relaxed)
            );
            on_main(move || {
                if let Ok(Ok(speaking)) = speaking {
                    timed(format!("round {round}: the microphone"), || {
                        drop(speaking.0)
                    });
                }
                timed(format!("round {round}: the hearing"), || drop(hearing.0));
            });
            BUSY.store(round, Ordering::Relaxed);
        }
        println!("DONE {count} rounds in {:?}", all.elapsed());
        std::process::exit(0);
    }

    pub fn main() {
        std::thread::spawn(rounds);
        std::thread::spawn(|| {
            loop {
                std::thread::sleep(Duration::from_millis(500));
                let held = BEGAN.lock().unwrap().clone();
                if let Some((began, what)) = held
                    && began.elapsed() > Duration::from_secs(6)
                {
                    println!("STUCK {what}");
                    std::thread::sleep(Duration::from_secs(40));
                    let still = BEGAN.lock().unwrap().is_some();
                    println!(
                        "AFTER 46 s it {}",
                        if still { "still hangs" } else { "went on" }
                    );
                    std::process::exit(3);
                }
            }
        });
        #[cfg(target_os = "ios")]
        unsafe {
            UIApplicationMain(0, ptr::null(), ptr::null(), ptr::null())
        };
        #[cfg(target_os = "macos")]
        loop {
            unsafe {
                CFRunLoopRunInMode(kCFRunLoopDefaultMode, 3600.0, 0);
                CFRunLoopRun();
            }
        }
    }
}
