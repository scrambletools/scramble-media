use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::say;
use scramble_media_clips::{
    Error, Picture, Settings, Studio, camera_size, clip_details, join_clips, video_fits,
};

pub const ALL: [(&str, fn()); 5] = [
    (
        "pictures_become_videos_that_join",
        pictures_become_videos_that_join,
    ),
    (
        "the_largest_size_can_be_recorded",
        the_largest_size_can_be_recorded,
    ),
    ("writing_takes", writing_takes),
    ("a_recording_ends_by_itself", a_recording_ends_by_itself),
    (
        "a_picture_of_another_size_is_refused",
        a_picture_of_another_size_is_refused,
    ),
];

fn place(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("scramble-clips-{}-{name}", std::process::id()))
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn picture((width, height): (u32, u32), color: [u8; 4]) -> Picture {
    Picture {
        width,
        height,
        pixels: color.repeat((width * height) as usize),
    }
}

fn recorded(
    studio: &mut Studio,
    file: &Path,
    size: (u32, u32),
    color: [u8; 4],
) -> Result<f32, Error> {
    let start = Instant::now();
    studio.draw(size, false, file)?;
    for _ in 0..20 {
        studio.add(picture(size, color))?;
        std::thread::sleep(Duration::from_millis(33));
    }
    studio.finish()?;
    Ok(start.elapsed().as_secs_f32())
}

fn pictures_become_videos_that_join() {
    let mut studio = Studio::default();

    let size = (640, 480);
    let took = recorded(&mut studio, &place("red.mp4"), size, [230, 20, 20, 255]).unwrap();
    recorded(&mut studio, &place("blue.mp4"), size, [20, 20, 230, 255]).unwrap();
    recorded(
        &mut studio,
        &place("small.mp4"),
        (320, 240),
        [20, 230, 20, 255],
    )
    .unwrap();
    let red = clip_details(&text(&place("red.mp4"))).unwrap();
    assert!(
        red.has_pictures && (0.5..took + 0.2).contains(&red.seconds),
        "{red:?} in {took} seconds"
    );

    join_clips(&[place("red.mp4"), place("blue.mp4")], &place("both.mp4")).unwrap();
    let both = clip_details(&text(&place("both.mp4"))).unwrap();
    let blue = clip_details(&text(&place("blue.mp4"))).unwrap();
    assert!(
        (both.seconds - red.seconds - blue.seconds).abs() < 0.2,
        "{both:?}"
    );
    let refused =
        join_clips(&[place("red.mp4"), place("small.mp4")], &place("odd.mp4")).unwrap_err();
    assert_eq!(refused, Error::Different);

    match studio.play(&text(&place("both.mp4")), 320) {
        Ok(()) => {
            let pictures = studio.pictures().unwrap();
            let seen: Vec<Picture> = std::iter::from_fn(|| pictures.next()).collect();
            let (first, last) = (seen.first().unwrap(), seen.last().unwrap());
            assert_eq!((first.width, first.height), (320, 240));
            let middle = |picture: &Picture| picture.pixels[(120 * 320 + 160) * 4..][..3].to_vec();
            let (first, last) = (middle(first), middle(last));
            assert!(
                first[0] > 200 && first[2] < 60,
                "the first is red: {first:?}"
            );
            assert!(last[2] > 200 && last[0] < 60, "the last is blue: {last:?}");
        }
        Err(problem) => say(&format!("nothing here plays video: {problem:?}")),
    }
    studio.stop();
    for name in ["red.mp4", "blue.mp4", "small.mp4", "both.mp4"] {
        std::fs::remove_file(place(name)).unwrap();
    }
}

fn the_largest_size_can_be_recorded() {
    let sizes = [
        (4096, 4096),
        (4096, 2304),
        (3840, 2160),
        (1920, 1080),
        (640, 480),
    ];
    say(&format!("the camera gives {:?}", camera_size(false)));
    let Some(size) = sizes.into_iter().find(|&size| video_fits(size)) else {
        return say("no video here");
    };
    let file = place("largest.mp4");
    say(&format!("the largest video is {size:?}"));
    recorded(&mut Studio::default(), &file, size, [230, 20, 20, 255]).unwrap();
    assert!(clip_details(&text(&file)).unwrap().has_pictures);
    std::fs::remove_file(&file).unwrap();
}

fn writing_takes() {
    let file = place("measured.mp4");
    for size in [(1080, 1080), (1920, 1080), (3840, 2160)] {
        if !video_fits(size) {
            say(&format!("{size:?} does not fit"));
            continue;
        }
        let mut studio = Studio::default();
        studio.draw(size, false, &file).unwrap();
        let start = Instant::now();
        for shade in 0..60u8 {
            studio
                .add(picture(size, [shade * 4, 90, 200, 255]))
                .unwrap();
        }
        studio.finish().unwrap();
        say(&format!("{size:?}: {:?} a picture", start.elapsed() / 60));
    }
    let _ = std::fs::remove_file(&file);
}

fn a_recording_ends_by_itself() {
    let file = place("short.mp4");
    let mut studio = Studio::new(Settings {
        longest: Some(Duration::from_millis(300)),
        ..Settings::default()
    });
    recorded(&mut studio, &file, (640, 480), [20, 230, 20, 255]).unwrap();
    let seconds = clip_details(&text(&file)).unwrap().seconds;
    assert!((0.1..0.5).contains(&seconds), "{seconds}");
    std::fs::remove_file(&file).unwrap();
}

fn a_picture_of_another_size_is_refused() {
    let file = place("size.mp4");
    let mut studio = Studio::default();
    studio.draw((640, 480), false, &file).unwrap();
    assert!(studio.add(picture((320, 240), [0, 0, 0, 255])).is_err());
}
