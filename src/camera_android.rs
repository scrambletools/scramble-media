//! An Android phone's cameras: what there is, and which way up each
//! gives its pictures. FFmpeg's `android_camera` input takes the pictures,
//! as the sensor sits in the phone, which is most often on its side.
#![allow(unsafe_code)]

use std::ffi::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicU8, Ordering};

use ffmpeg::format::Pixel;
use ffmpeg_next as ffmpeg;

use crate::capture::Camera;

/// `ACAMERA_LENS_FACING` and `ACAMERA_SENSOR_ORIENTATION`.
const LENS_FACING: u32 = 0x0008_0005;
const SENSOR_ORIENTATION: u32 = 0x000e_000e;
const FACING_FRONT: u8 = 0;
const FACING_BACK: u8 = 1;

#[repr(C)]
struct IdList {
    count: c_int,
    ids: *const *const c_char,
}

/// `ACameraMetadata_const_entry`, whose data is of the type its tag has.
#[repr(C)]
struct Entry {
    tag: u32,
    kind: u8,
    count: u32,
    data: *const c_void,
}

#[link(name = "camera2ndk")]
unsafe extern "C" {
    fn ACameraManager_create() -> *mut c_void;
    fn ACameraManager_delete(manager: *mut c_void);
    fn ACameraManager_getCameraIdList(manager: *mut c_void, list: *mut *mut IdList) -> c_int;
    fn ACameraManager_deleteCameraIdList(list: *mut IdList);
    fn ACameraManager_getCameraCharacteristics(
        manager: *mut c_void,
        id: *const c_char,
        metadata: *mut *mut c_void,
    ) -> c_int;
    fn ACameraMetadata_getConstEntry(metadata: *const c_void, tag: u32, entry: *mut Entry)
    -> c_int;
    fn ACameraMetadata_free(metadata: *mut c_void);
}

/// Which way a camera looks, and how far clockwise its pictures turn to
/// be upright, in degrees, while the phone is held as it is made to be.
#[derive(Clone, Copy)]
struct Placed {
    facing: Option<u8>,
    orientation: i32,
}

/// Every camera in the order Android lists them, by which FFmpeg's input
/// numbers them.
fn placed() -> Vec<Placed> {
    let mut cameras = Vec::new();
    // SAFETY: Android's camera calls as its headers have them: each thing
    // made is checked and let go of, and read only until then.
    unsafe {
        let manager = ACameraManager_create();
        if manager.is_null() {
            return cameras;
        }
        let mut list = std::ptr::null_mut();
        if ACameraManager_getCameraIdList(manager, &mut list) == 0 && !list.is_null() {
            for index in 0..usize::try_from((*list).count).unwrap_or(0) {
                let mut camera = Placed {
                    facing: None,
                    orientation: 0,
                };
                let mut metadata = std::ptr::null_mut();
                let id = *(*list).ids.add(index);
                if ACameraManager_getCameraCharacteristics(manager, id, &mut metadata) == 0 {
                    let entry = |tag| {
                        let mut entry = Entry {
                            tag: 0,
                            kind: 0,
                            count: 0,
                            data: std::ptr::null(),
                        };
                        (ACameraMetadata_getConstEntry(metadata, tag, &mut entry) == 0
                            && entry.count > 0)
                            .then_some(entry.data)
                    };
                    camera.facing = entry(LENS_FACING).map(|data| *data.cast::<u8>());
                    camera.orientation =
                        entry(SENSOR_ORIENTATION).map_or(0, |data| *data.cast::<i32>());
                    ACameraMetadata_free(metadata);
                }
                cameras.push(camera);
            }
            ACameraManager_deleteCameraIdList(list);
        }
        ACameraManager_delete(manager);
    }
    cameras
}

/// The first camera on the back and the first on the front, then any that
/// is neither, as one plugged in. A phone's further ones are lenses of
/// these, which Android switches between by itself.
pub(crate) fn cameras() -> Vec<Camera> {
    let placed = placed();
    let first = |facing| {
        placed
            .iter()
            .position(|camera| camera.facing == Some(facing))
    };
    let mut cameras = Vec::new();
    let mut push = |index: usize, name: String| {
        cameras.push(Camera {
            input: "android_camera".to_owned(),
            id: index.to_string(),
            name,
        });
    };
    if let Some(index) = first(FACING_BACK) {
        push(index, "Back camera".to_owned());
    }
    if let Some(index) = first(FACING_FRONT) {
        push(index, "Front camera".to_owned());
    }
    for (index, camera) in placed.iter().enumerate() {
        if !matches!(camera.facing, Some(FACING_BACK | FACING_FRONT)) {
            push(index, format!("Camera {}", index + 1));
        }
    }
    cameras
}

/// How far the display is turned from how the phone is made to be held,
/// in quarters, as the app last said.
static DISPLAY: AtomicU8 = AtomicU8::new(0);

/// Says how far the display is turned: `Display.getRotation()`.
pub fn set_display_rotation(quarters: u8) {
    DISPLAY.store(quarters % 4, Ordering::Relaxed);
}

/// Turns a camera's pictures upright.
pub(crate) struct Upright {
    placed: Placed,
    turns: u8,
    graph: Option<(ffmpeg::filter::Graph, (u32, u32, Pixel, u8))>,
}

impl Upright {
    /// For the camera FFmpeg's input knows as `id`.
    pub fn new(id: &str) -> Self {
        let placed = id
            .parse()
            .ok()
            .and_then(|index: usize| placed().get(index).copied())
            .unwrap_or(Placed {
                facing: None,
                orientation: 0,
            });
        let mut upright = Self {
            placed,
            turns: 0,
            graph: None,
        };
        upright.follow();
        upright
    }

    /// Takes how the phone is held now, as while nothing records: a
    /// recording keeps the way it began.
    pub fn follow(&mut self) {
        let sensor = self.placed.orientation.rem_euclid(360) / 90;
        let display = i32::from(DISPLAY.load(Ordering::Relaxed));
        let turns = match self.placed.facing {
            Some(FACING_FRONT) => sensor + display,
            Some(FACING_BACK) => sensor - display,
            // One plugged in does not turn with the phone.
            _ => 0,
        };
        self.turns = turns.rem_euclid(4) as u8;
    }

    /// `frame` turned upright; as it is where that fails.
    pub fn turn(&mut self, frame: ffmpeg::frame::Video) -> ffmpeg::frame::Video {
        let turn = match self.turns {
            1 => "transpose=clock",
            2 => "hflip,vflip",
            3 => "transpose=cclock",
            _ => return frame,
        };
        let shape = (frame.width(), frame.height(), frame.format(), self.turns);
        if self.graph.as_ref().is_none_or(|(_, built)| *built != shape) {
            self.graph = build(shape, turn).ok().map(|graph| (graph, shape));
        }
        let turned = self.graph.as_mut().and_then(|(graph, _)| {
            graph.get("in")?.source().add(&frame).ok()?;
            let mut turned = ffmpeg::frame::Video::empty();
            graph.get("out")?.sink().frame(&mut turned).ok()?;
            Some(turned)
        });
        turned.unwrap_or(frame)
    }
}

fn build(
    (width, height, format, _): (u32, u32, Pixel, u8),
    turn: &str,
) -> Result<ffmpeg::filter::Graph, ffmpeg::Error> {
    let mut graph = ffmpeg::filter::Graph::new();
    let arguments = format!(
        "video_size={width}x{height}:pix_fmt={}:time_base=1/1000000:pixel_aspect=1/1",
        format
            .descriptor()
            .map_or("nv12", |descriptor| descriptor.name()),
    );
    let find = |name| ffmpeg::filter::find(name).ok_or(ffmpeg::Error::FilterNotFound);
    graph.add(&find("buffer")?, "in", &arguments)?;
    graph.add(&find("buffersink")?, "out", "")?;
    graph.output("in", 0)?.input("out", 0)?.parse(turn)?;
    graph.validate()?;
    Ok(graph)
}
