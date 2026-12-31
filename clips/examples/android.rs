//! What `clips/android/test.sh` runs in an emulator.
#![cfg(target_os = "android")]

#[path = "../tests/shared/mod.rs"]
mod shared;

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::Path;
use std::time::Duration;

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
    let began = std::time::Instant::now();
    let seen: Vec<Picture> = std::iter::from_fn(|| {
        pictures
            .next()
            .filter(|_| began.elapsed() < Duration::from_secs(3))
    })
    .collect();
    studio.finish().unwrap();
    let first = seen.first().unwrap();
    let details = clip_details(&file.to_string_lossy()).unwrap();
    say(&format!(
        "{} pictures of {}x{}, {details:?}",
        seen.len(),
        first.width,
        first.height
    ));
    assert!(details.has_pictures && (2.0..5.0).contains(&details.seconds) && seen.len() > 15);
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
        let picture = camera.picture().unwrap();
        assert!(picture.width.max(picture.height) <= 640);
    });
    check("film the back camera", film_of(false, "back.mp4"));
    check("film the front camera", film_of(true, "front.mp4"));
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
        let address = "https://raw.githubusercontent.com/scrambletools/scramble-media/media-view/view/tests/bars.mp4";
        let details = clip_details(address).unwrap();
        assert!(details.has_pictures && details.bytes == 0, "{details:?}");
        let mut studio = Studio::default();
        studio.play(address, 640).unwrap();
        assert!(studio.pictures().unwrap().next().is_some());
    });
    check("join", shared::pictures_become_videos_that_join);
    check("largest size", shared::the_largest_size_can_be_recorded);
    check("end by itself", shared::a_recording_ends_by_itself);
    check("another size", shared::a_picture_of_another_size_is_refused);
    check("speed", shared::writing_takes);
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
