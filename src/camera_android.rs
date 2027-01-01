#![allow(unsafe_code)]

use std::ffi::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicU8, Ordering};

use ffmpeg::format::Pixel;
use ffmpeg_next as ffmpeg;

use crate::capture::Camera;

// `ACAMERA_LENS_FACING` and `ACAMERA_SENSOR_ORIENTATION`.
const LENS_FACING: u32 = 0x0008_0005;
const SENSOR_ORIENTATION: u32 = 0x000e_000e;
// `ACAMERA_SCALER_AVAILABLE_MIN_FRAME_DURATIONS`: format, width, height and nanoseconds of each.
const FRAME_DURATIONS: u32 = 0x000d_000b;
/// `AIMAGE_FORMAT_YUV_420_888`, which FFmpeg's input reads.
const YUV: i64 = 0x23;
const FACING_FRONT: u8 = 0;
const FACING_BACK: u8 = 1;

#[repr(C)]
struct IdList {
    count: c_int,
    ids: *const *const c_char,
}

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

#[derive(Clone, Default)]
struct Placed {
    facing: Option<u8>,
    orientation: i32,
    /// Each size, with its most pictures a second.
    sizes: Vec<((u32, u32), f64)>,
}

/// In Android's order, by which FFmpeg's input numbers them.
fn placed() -> Vec<Placed> {
    let mut cameras = Vec::new();
    // SAFETY: each thing made is checked, and read only until it is freed.
    unsafe {
        let manager = ACameraManager_create();
        if manager.is_null() {
            return cameras;
        }
        let mut list = std::ptr::null_mut();
        if ACameraManager_getCameraIdList(manager, &mut list) == 0 && !list.is_null() {
            for index in 0..usize::try_from((*list).count).unwrap_or(0) {
                let mut camera = Placed::default();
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
                            .then_some((entry.data, entry.count as usize))
                    };
                    camera.facing = entry(LENS_FACING).map(|(data, _)| *data.cast::<u8>());
                    camera.orientation =
                        entry(SENSOR_ORIENTATION).map_or(0, |(data, _)| *data.cast::<i32>());
                    if let Some((data, count)) = entry(FRAME_DURATIONS) {
                        let data = data.cast::<i64>();
                        camera.sizes = (0..count / 4)
                            .map(|at| data.add(at * 4).cast::<[i64; 4]>().read_unaligned())
                            .filter_map(speed)
                            .collect();
                    }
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

fn speed([format, width, height, nanoseconds]: [i64; 4]) -> Option<((u32, u32), f64)> {
    (format == YUV && nanoseconds > 0).then_some((
        (u32::try_from(width).ok()?, u32::try_from(height).ok()?),
        1e9 / nanoseconds as f64,
    ))
}

/// The sizes camera `id` gives, each with its most pictures a second.
pub(crate) fn sizes(id: &str) -> Vec<((u32, u32), f64)> {
    id.parse::<usize>()
        .ok()
        .and_then(|index| placed().into_iter().nth(index))
        .map(|camera| camera.sizes)
        .unwrap_or_default()
}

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

/// Whether the camera faces the person who holds the phone.
pub fn is_front(camera: &Camera) -> bool {
    camera
        .id
        .parse::<usize>()
        .ok()
        .and_then(|index| placed().get(index)?.facing)
        == Some(FACING_FRONT)
}

static DISPLAY: AtomicU8 = AtomicU8::new(0);

pub fn set_display_rotation(quarters: u8) {
    DISPLAY.store(quarters % 4, Ordering::Relaxed);
}

pub(crate) struct Upright {
    placed: Placed,
    turns: u8,
    graph: Option<(ffmpeg::filter::Graph, (u32, u32, Pixel, u8))>,
}

impl Upright {
    pub fn new(id: &str) -> Self {
        let placed = id
            .parse()
            .ok()
            .and_then(|index: usize| placed().into_iter().nth(index))
            .unwrap_or_default();
        let mut upright = Self {
            placed,
            turns: 0,
            graph: None,
        };
        upright.follow();
        upright
    }

    pub fn follow(&mut self) {
        let sensor = self.placed.orientation.rem_euclid(360) / 90;
        let display = i32::from(DISPLAY.load(Ordering::Relaxed));
        let turns = match self.placed.facing {
            Some(FACING_FRONT) => sensor + display,
            Some(FACING_BACK) => sensor - display,
            _ => 0,
        };
        self.turns = turns.rem_euclid(4) as u8;
    }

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

/// An app has threads for what Android's camera tells it, and a program in the shell has none.
#[cfg(test)]
pub(crate) fn answer_binder() {
    // SAFETY: a function of Android's own that takes and gives nothing.
    unsafe {
        let library = libloading::Library::new("libbinder_ndk.so").expect("binder");
        let start: libloading::Symbol<unsafe extern "C" fn()> = library
            .get(b"ABinderProcess_startThreadPool\0")
            .expect("binder's threads");
        start();
        std::mem::forget(library);
    }
}
