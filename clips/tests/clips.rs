use std::path::{Path, PathBuf};
use std::time::Duration;

use scramble_media_clips::{
    Error, Picture, Settings, Studio, camera_size, clip_details, join_clips, video_fits,
};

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
) -> Result<(), Error> {
    studio.draw(size, false, file)?;
    for _ in 0..20 {
        studio.add(picture(size, color))?;
        std::thread::sleep(Duration::from_millis(33));
    }
    studio.finish()
}

#[test]
fn pictures_become_videos_that_join() {
    let folder = std::env::temp_dir().join(format!("scramble-clips-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let place = |name: &str| -> PathBuf { folder.join(name) };
    let text = |name: &str| place(name).to_string_lossy().into_owned();
    let mut studio = Studio::default();

    let size = (640, 480);
    recorded(&mut studio, &place("red.mp4"), size, [230, 20, 20, 255]).unwrap();
    recorded(&mut studio, &place("blue.mp4"), size, [20, 20, 230, 255]).unwrap();
    recorded(
        &mut studio,
        &place("small.mp4"),
        (320, 240),
        [20, 230, 20, 255],
    )
    .unwrap();
    let red = clip_details(&text("red.mp4")).unwrap();
    assert!(
        red.has_pictures && (0.5..2.0).contains(&red.seconds),
        "{red:?}"
    );

    join_clips(&[place("red.mp4"), place("blue.mp4")], &place("both.mp4")).unwrap();
    let both = clip_details(&text("both.mp4")).unwrap();
    let blue = clip_details(&text("blue.mp4")).unwrap();
    assert!(
        (both.seconds - red.seconds - blue.seconds).abs() < 0.2,
        "{both:?}"
    );
    let refused =
        join_clips(&[place("red.mp4"), place("small.mp4")], &place("odd.mp4")).unwrap_err();
    assert_eq!(refused, Error::Different);

    match studio.play(&text("both.mp4"), 320) {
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
        Err(problem) => println!("nothing here plays video: {problem:?}"),
    }
    studio.stop();
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn the_largest_size_can_be_recorded() {
    let sizes = [
        (4096, 4096),
        (4096, 2304),
        (3840, 2160),
        (1920, 1080),
        (640, 480),
    ];
    println!("the camera gives {:?}", camera_size(false));
    let Some(size) = sizes.into_iter().find(|&size| video_fits(size)) else {
        return println!("no video here");
    };
    let file =
        std::env::temp_dir().join(format!("scramble-clips-largest-{}.mp4", std::process::id()));
    println!("the largest video is {size:?}");
    recorded(&mut Studio::default(), &file, size, [230, 20, 20, 255]).unwrap();
    assert!(clip_details(&file.to_string_lossy()).unwrap().has_pictures);
    std::fs::remove_file(&file).unwrap();
}

#[test]
#[ignore = "a measurement"]
fn writing_takes() {
    let file = std::env::temp_dir().join("scramble-clips-measured.mp4");
    for size in [(1080, 1080), (1920, 1080), (3840, 2160)] {
        let mut studio = Studio::default();
        studio.draw(size, false, &file).unwrap();
        let start = std::time::Instant::now();
        for shade in 0..60u8 {
            studio
                .add(picture(size, [shade * 4, 90, 200, 255]))
                .unwrap();
        }
        studio.finish().unwrap();
        println!("{size:?}: {:?} a picture", start.elapsed() / 60);
    }
    let _ = std::fs::remove_file(&file);
}

#[test]
fn a_recording_ends_by_itself() {
    let file =
        std::env::temp_dir().join(format!("scramble-clips-short-{}.mp4", std::process::id()));
    let mut studio = Studio::new(Settings {
        longest: Some(Duration::from_millis(300)),
        ..Settings::default()
    });
    recorded(&mut studio, &file, (640, 480), [20, 230, 20, 255]).unwrap();
    let seconds = clip_details(&file.to_string_lossy()).unwrap().seconds;
    assert!((0.1..0.5).contains(&seconds), "{seconds}");
    std::fs::remove_file(&file).unwrap();
}

#[test]
fn a_picture_of_another_size_is_refused() {
    let file = std::env::temp_dir().join(format!("scramble-clips-size-{}.mp4", std::process::id()));
    let mut studio = Studio::default();
    studio.draw((640, 480), false, &file).unwrap();
    assert!(studio.add(picture((320, 240), [0, 0, 0, 255])).is_err());
}
