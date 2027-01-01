//! What `clips/android/test.sh` runs in an emulator.
#![cfg(target_os = "android")]

#[path = "../tests/shared/mod.rs"]
mod shared;

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::Path;
use std::time::{Duration, Instant};

use scramble_media_clips::{Camera, Picture, Settings, Studio, android, camera_size, clip_details};

#[link(name = "log")]
unsafe extern "C" {
    fn __android_log_write(level: c_int, tag: *const c_char, text: *const c_char) -> c_int;
}

fn say(text: &str) {
    let text = CString::new(text.replace('\0', "")).unwrap_or_default();
    // SAFETY: both texts end with a zero.
    unsafe { __android_log_write(4, c"clips".as_ptr(), text.as_ptr()) };
}

fn check(name: &str, run: impl FnOnce() + std::panic::UnwindSafe) {
    say(&format!(
        "{} {name}",
        if std::panic::catch_unwind(run).is_ok() {
            "PASS"
        } else {
            "FAIL"
        }
    ));
}

fn film(front: bool, file: &Path) {
    let mut studio = Studio::default();
    studio.film(front, file).unwrap();
    let pictures = studio.pictures().unwrap();
    let began = Instant::now();
    let (mut seen, mut last, mut longest) = (Vec::new(), began, Duration::ZERO);
    // Android 9's emulated camera stops at times, and is opened again.
    while began.elapsed() < Duration::from_secs(if seen.len() < 30 { 45 } else { 3 }) {
        if let Some(picture) = pictures.next() {
            longest = longest.max(last.elapsed());
            last = Instant::now();
            seen.push(picture);
        }
    }
    longest = longest.max(last.elapsed());
    let filmed = began.elapsed().as_secs_f32();
    studio.finish().unwrap();
    let (first, last) = (seen.first().unwrap(), seen.last().unwrap());
    let details = clip_details(&file.to_string_lossy()).unwrap();
    say(&format!(
        "{} pictures of {}x{}, at most {longest:?} apart, {details:?}",
        seen.len(),
        first.width,
        first.height
    ));
    assert!(details.has_pictures && seen.len() >= 30);
    assert!((2.0..filmed + 2.0).contains(&details.seconds));
    let shades = |picture: &Picture| {
        picture
            .pixels
            .iter()
            .map(|&shade| u64::from(shade))
            .sum::<u64>()
    };
    assert!(
        shades(first) / first.pixels.len() as u64 > 70,
        "the camera sees nothing"
    );
    let colors = last.pixels.as_chunks::<4>().0.iter();
    let mut plain = format!("P6 {} {} 255\n", last.width, last.height).into_bytes();
    plain.extend(colors.flat_map(|pixel| &pixel[..3]));
    std::fs::write(file.with_extension("ppm"), plain).unwrap();
}

/// `clips/android/test.sh` does what is asked for here.
fn film_while(asked: &str, seconds: u64, file: &Path) -> (f32, f32) {
    let mut studio = Studio::default();
    studio.film(false, file).unwrap();
    let pictures = studio.pictures().unwrap();
    let began = Instant::now();
    let film = |seconds| {
        let until = Instant::now() + Duration::from_secs(seconds);
        while Instant::now() < until {
            pictures.next();
        }
    };
    film(3);
    say(&format!("PLEASE {asked}"));
    film(seconds);
    let filmed = began.elapsed().as_secs_f32();
    assert!(studio.is_recording());
    studio.finish().unwrap();
    assert!(!studio.is_recording());
    let details = clip_details(&file.to_string_lossy()).unwrap();
    say(&format!("{asked}: {details:?} in {filmed} seconds"));
    (details.seconds, filmed)
}

fn sees(camera: &Camera) -> bool {
    (0..45).any(|_| camera.picture().is_some())
}

fn goes_dark(camera: &Camera) -> bool {
    let asked = Instant::now();
    let mut dark = Instant::now();
    while asked.elapsed() < Duration::from_secs(15) {
        if camera.picture().is_some() {
            dark = Instant::now();
        } else if dark.elapsed() > Duration::from_secs(2) {
            return true;
        }
    }
    false
}

fn run(folder: &Path) {
    let film_of = |front, name: &str| {
        let file = folder.join(name);
        move || film(front, &file)
    };
    say(&format!(
        "the cameras give {:?} and {:?}",
        camera_size(false),
        camera_size(true)
    ));
    check("camera sizes", || assert!(camera_size(false).is_some()));
    check("the camera alone", || {
        let camera = Camera::default();
        camera.start(true, 640).unwrap();
        let picture = (0..15).find_map(|_| camera.picture()).unwrap();
        assert!(picture.width.max(picture.height) <= 640);
    });
    check("film the back camera", film_of(false, "back.mp4"));
    check("film the front camera", film_of(true, "front.mp4"));
    check("film with the screen turned", || {
        say("PLEASE turn the screen");
        std::thread::sleep(Duration::from_secs(4));
        film(false, &folder.join("turned.mp4"));
        film(true, &folder.join("turned-front.mp4"));
        say("PLEASE stand the screen up");
        std::thread::sleep(Duration::from_secs(4));
    });
    check("a headset doesn't end a recording", || {
        let (seconds, filmed) = film_while("plug a headset in", 6, &folder.join("headset.mp4"));
        assert!((filmed - seconds).abs() < 1.0);
    });
    check("a headset doesn't end a sound", || {
        let file = folder.join("unplugged.m4a");
        let mut studio = Studio::default();
        studio.listen(&file).unwrap();
        std::thread::sleep(Duration::from_secs(2));
        say("PLEASE pull the headset out");
        std::thread::sleep(Duration::from_secs(5));
        studio.finish().unwrap();
        let details = clip_details(&file.to_string_lossy()).unwrap();
        assert!((6.0..8.0).contains(&details.seconds), "{details:?}");
    });
    check("a recording ends when the camera is taken away", || {
        let (seconds, filmed) = film_while("take the camera away", 6, &folder.join("taken.mp4"));
        assert!(seconds > 2.0 && filmed - seconds > 3.0);
        say("PLEASE give the camera back");
        std::thread::sleep(Duration::from_secs(2));
    });
    check("the camera comes back once it is given back", || {
        let camera = Camera::default();
        camera.start(false, 640).unwrap();
        assert!(sees(&camera));
        say("PLEASE take the camera away");
        assert!(goes_dark(&camera), "it stays on");
        say("PLEASE give the camera back");
        assert!(sees(&camera), "it stays off");
    });
    check("the camera comes back after a recording took it", || {
        let camera = Camera::default();
        camera.start(false, 640).unwrap();
        assert!(sees(&camera));
        film(false, &folder.join("between.mp4"));
        assert!(sees(&camera), "it stays off");
    });
    check("the camera is off while the app is off the screen", || {
        let camera = Camera::default();
        camera.start(false, 640).unwrap();
        assert!(sees(&camera));
        say("PLEASE leave the screen for a moment");
        assert!(goes_dark(&camera), "it stays on");
        assert!(sees(&camera), "it stays off");
    });
    check("a recording ends when the app leaves the screen", || {
        let asked = "leave the screen for a moment";
        let (seconds, filmed) = film_while(asked, 14, &folder.join("left.mp4"));
        assert!(seconds > 2.0 && filmed - seconds > 4.0);
    });
    check("listen", || {
        let file = folder.join("sound.m4a");
        let mut studio = Studio::default();
        studio.listen(&file).unwrap();
        std::thread::sleep(Duration::from_secs(2));
        studio.finish().unwrap();
        let details = clip_details(&file.to_string_lossy()).unwrap();
        assert!(
            !details.has_pictures && (1.5..2.5).contains(&details.seconds),
            "{details:?}"
        );
        studio.play(&file.to_string_lossy(), 640).unwrap();
        assert!(studio.is_playing());
        std::thread::sleep(Duration::from_secs(4));
        assert!(!studio.is_playing());
    });
    check("the last picture stays until the end", || {
        let file = folder.join("last.mp4");
        let mut studio = Studio::default();
        studio.draw((640, 480), false, &file).unwrap();
        for shade in 0..10u8 {
            studio
                .add(Picture {
                    width: 640,
                    height: 480,
                    pixels: [shade * 20, 90, 200, 255].repeat(640 * 480),
                })
                .unwrap();
            std::thread::sleep(Duration::from_millis(33));
        }
        std::thread::sleep(Duration::from_millis(1500));
        studio.finish().unwrap();
        let details = clip_details(&file.to_string_lossy()).unwrap();
        assert!((1.7..2.5).contains(&details.seconds), "{details:?}");
    });
    check("a late last picture doesn't make a video longer", || {
        let file = folder.join("late.mp4");
        let mut studio = Studio::default();
        studio.draw((640, 480), false, &file).unwrap();
        for shade in [40, 200] {
            studio
                .add(Picture {
                    width: 640,
                    height: 480,
                    pixels: [shade, 90, 200, 255].repeat(640 * 480),
                })
                .unwrap();
            if shade == 40 {
                std::thread::sleep(Duration::from_secs(2));
            }
        }
        studio.finish().unwrap();
        let details = clip_details(&file.to_string_lossy()).unwrap();
        assert!((1.9..2.5).contains(&details.seconds), "{details:?}");
    });
    check("draw with sound", || {
        let file = folder.join("drawn.mp4");
        let mut studio = Studio::new(Settings {
            longest: Some(Duration::from_secs(2)),
            ..Settings::default()
        });
        studio.draw((640, 480), true, &file).unwrap();
        for shade in 0..90u8 {
            let pixels = [shade * 2, 90, 200, 255].repeat(640 * 480);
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
        let details = clip_details(&file.to_string_lossy()).unwrap();
        assert!((1.8..2.2).contains(&details.seconds), "{details:?}");
    });
    check("an unfinished recording goes away", || {
        let file = folder.join("stopped.mp4");
        let mut studio = Studio::default();
        studio.film(false, &file).unwrap();
        studio.stop();
        assert!(!file.exists());
    });
    check("play from an address", || {
        let address = "https://raw.githubusercontent.com/scrambletools/scramble-media/main/view/tests/bars.mp4";
        let details = clip_details(address).unwrap();
        assert!(details.has_pictures && details.bytes == 0, "{details:?}");
        let mut studio = Studio::default();
        studio.play(address, 640).unwrap();
        assert!(studio.pictures().unwrap().next().is_some());
    });
    for (name, run) in shared::ALL {
        check(name, run);
    }
    say("done");
}

/// # Safety
/// Android calls it with the activity it has made.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ANativeActivity_onCreate(
    activity: *mut ndk_sys::ANativeActivity,
    _saved: *mut c_void,
    _size: usize,
) {
    // SAFETY: the activity lasts as long as this app's process, and nothing else reads the environment yet.
    let folder = unsafe {
        android::set_java((*activity).vm.cast(), (*activity).clazz.cast());
        let folder = CStr::from_ptr((*activity).internalDataPath)
            .to_string_lossy()
            .into_owned();
        std::env::set_var("TMPDIR", &folder);
        folder
    };
    std::panic::set_hook(Box::new(|problem| say(&problem.to_string())));
    std::thread::spawn(move || run(Path::new(&folder)));
}
