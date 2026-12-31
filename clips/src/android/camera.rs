use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use ndk::media::image_reader::{AcquireResult, Image, ImageFormat, ImageReader};

use super::java;
use crate::frames::{Frames, shrunk};
use crate::yuv::Yuv;
use crate::{Error, Picture, Result};

type Pointer = *mut c_void;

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

#[repr(C)]
struct DeviceEvents {
    context: *const AtomicBool,
    disconnected: extern "C" fn(*const AtomicBool, Pointer),
    failed: extern "C" fn(*const AtomicBool, Pointer, c_int),
}

#[repr(C)]
struct SessionEvents {
    context: *const c_void,
    closed: extern "C" fn(*const c_void, Pointer),
    ready: extern "C" fn(*const c_void, Pointer),
    active: extern "C" fn(*const c_void, Pointer),
}

#[link(name = "camera2ndk")]
unsafe extern "C" {
    fn ACameraManager_create() -> Pointer;
    fn ACameraManager_delete(manager: Pointer);
    fn ACameraManager_getCameraIdList(manager: Pointer, list: *mut *mut IdList) -> c_int;
    fn ACameraManager_deleteCameraIdList(list: *mut IdList);
    fn ACameraManager_getCameraCharacteristics(
        manager: Pointer,
        id: *const c_char,
        about: *mut Pointer,
    ) -> c_int;
    fn ACameraMetadata_getConstEntry(about: Pointer, tag: u32, entry: *mut Entry) -> c_int;
    fn ACameraMetadata_free(about: Pointer);
    fn ACameraManager_openCamera(
        manager: Pointer,
        id: *const c_char,
        events: *const DeviceEvents,
        device: *mut Pointer,
    ) -> c_int;
    fn ACameraDevice_close(device: Pointer) -> c_int;
    fn ACameraDevice_createCaptureRequest(
        device: Pointer,
        template: c_int,
        request: *mut Pointer,
    ) -> c_int;
    fn ACameraDevice_createCaptureSession(
        device: Pointer,
        outputs: Pointer,
        events: *const SessionEvents,
        session: *mut Pointer,
    ) -> c_int;
    fn ACaptureSessionOutputContainer_create(container: *mut Pointer) -> c_int;
    fn ACaptureSessionOutputContainer_add(container: Pointer, output: Pointer) -> c_int;
    fn ACaptureSessionOutputContainer_free(container: Pointer);
    fn ACaptureSessionOutput_create(window: Pointer, output: *mut Pointer) -> c_int;
    fn ACaptureSessionOutput_free(output: Pointer);
    fn ACameraOutputTarget_create(window: Pointer, target: *mut Pointer) -> c_int;
    fn ACameraOutputTarget_free(target: Pointer);
    fn ACaptureRequest_addTarget(request: Pointer, target: Pointer) -> c_int;
    fn ACaptureRequest_free(request: Pointer);
    fn ACameraCaptureSession_setRepeatingRequest(
        session: Pointer,
        events: *const c_void,
        count: c_int,
        requests: *mut Pointer,
        sequence: *mut c_int,
    ) -> c_int;
    fn ACameraCaptureSession_close(session: Pointer);
}

const LENS_FACING: u32 = 0x0008_0005;
const STREAM_CONFIGURATIONS: u32 = 0x000d_000a;
const SENSOR_ORIENTATION: u32 = 0x000e_000e;
const FACING_FRONT: u8 = 0;
const FACING_BACK: u8 = 1;
const PERMISSION_DENIED: c_int = -10013;
const FOR_RECORDING: c_int = 3;
const YUV_420_888: i32 = 0x23;
const STALL: Duration = Duration::from_secs(3);

struct Placed {
    id: CString,
    facing: Option<u8>,
    /// The quarters by which the sensor stands turned in the device.
    turned: u8,
    sizes: Vec<(i32, i32)>,
}

struct Manager(Pointer);

impl Manager {
    fn new() -> Option<Self> {
        // SAFETY: it needs nothing.
        let manager = unsafe { ACameraManager_create() };
        (!manager.is_null()).then_some(Self(manager))
    }

    fn cameras(&self) -> Vec<Placed> {
        let mut cameras = Vec::new();
        let mut list = null_mut();
        // SAFETY: each thing made is checked, and read only until it is freed.
        unsafe {
            if ACameraManager_getCameraIdList(self.0, &mut list) != 0 || list.is_null() {
                return cameras;
            }
            for number in 0..usize::try_from((*list).count).unwrap_or(0) {
                let id = CStr::from_ptr(*(*list).ids.add(number)).to_owned();
                let mut about = null_mut();
                if ACameraManager_getCameraCharacteristics(self.0, id.as_ptr(), &mut about) != 0 {
                    continue;
                }
                let entry = |tag| {
                    let mut entry = Entry {
                        tag: 0,
                        kind: 0,
                        count: 0,
                        data: null(),
                    };
                    let found = ACameraMetadata_getConstEntry(about, tag, &mut entry) == 0
                        && entry.count > 0;
                    found.then_some(entry)
                };
                let sizes = entry(STREAM_CONFIGURATIONS).map_or(Vec::new(), |entry| {
                    let values =
                        std::slice::from_raw_parts(entry.data.cast::<i32>(), entry.count as usize);
                    let for_pictures = |of: &&[i32; 4]| of[0] == YUV_420_888 && of[3] == 0;
                    values
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .filter(for_pictures)
                        .map(|of| (of[1], of[2]))
                        .collect()
                });
                cameras.push(Placed {
                    id,
                    facing: entry(LENS_FACING).map(|entry| *entry.data.cast::<u8>()),
                    turned: entry(SENSOR_ORIENTATION)
                        .map_or(0, |entry| (*entry.data.cast::<i32>() / 90 % 4) as u8),
                    sizes,
                });
                ACameraMetadata_free(about);
            }
            ACameraManager_deleteCameraIdList(list);
        }
        cameras
    }

    /// The camera on that side, or whichever there is.
    fn camera(&self, front: bool) -> Option<Placed> {
        let facing = Some(if front { FACING_FRONT } else { FACING_BACK });
        let mut cameras = self.cameras();
        let number = cameras
            .iter()
            .position(|camera| camera.facing == facing)
            .unwrap_or(0);
        (number < cameras.len()).then(|| cameras.swap_remove(number))
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        // SAFETY: it's this one's own.
        unsafe { ACameraManager_delete(self.0) };
    }
}

fn is_usual((width, height): (i32, i32)) -> bool {
    width * 3 == height * 4
}

pub fn largest(front: bool) -> Option<(u32, u32)> {
    let sizes = Manager::new()?.camera(front)?.sizes;
    let area = |&(width, height): &(i32, i32)| width * height;
    let usual = sizes
        .iter()
        .copied()
        .filter(|&size| is_usual(size))
        .max_by_key(area);
    let (width, height) = usual.or_else(|| sizes.into_iter().max_by_key(area))?;
    Some((width as u32, height as u32))
}

fn nearest(sizes: &[(i32, i32)], side: u32) -> Option<(i32, i32)> {
    let side = side as i32;
    sizes.iter().copied().min_by_key(|&(width, height)| {
        let longer = width.max(height);
        (
            longer > side,
            longer < side * 3 / 4,
            !is_usual((width, height)),
            longer.abs_diff(side),
        )
    })
}

extern "C" fn disconnected(is_gone: *const AtomicBool, _device: Pointer) {
    // SAFETY: it outlives the device.
    unsafe { &*is_gone }.store(true, Ordering::Relaxed);
}

extern "C" fn device_failed(is_gone: *const AtomicBool, device: Pointer, _error: c_int) {
    disconnected(is_gone, device);
}

extern "C" fn unheard(_context: *const c_void, _session: Pointer) {}

/// A camera filling a reader with pictures.
struct Running {
    reader: ImageReader,
    session: Pointer,
    request: Pointer,
    target: Pointer,
    output: Pointer,
    outputs: Pointer,
    device: Pointer,
    is_gone: Box<AtomicBool>,
    _manager: Manager,
}

impl Running {
    fn start(manager: Manager, camera: &Placed, side: u32) -> Result<Self> {
        let (width, height) = nearest(&camera.sizes, side).ok_or(Error::Unavailable)?;
        let reader = ImageReader::new(width, height, ImageFormat::YUV_420_888, 3)
            .map_err(|_| Error::Unavailable)?;
        let window = reader.window().map_err(|_| Error::Unavailable)?;
        let window = window.ptr().as_ptr().cast();
        let mut running = Self {
            reader,
            session: null_mut(),
            request: null_mut(),
            target: null_mut(),
            output: null_mut(),
            outputs: null_mut(),
            device: null_mut(),
            is_gone: Box::default(),
            _manager: manager,
        };
        let device = DeviceEvents {
            context: &*running.is_gone,
            disconnected,
            failed: device_failed,
        };
        SEEN.iter()
            .for_each(|seen| seen.store(0, Ordering::Relaxed));
        let events = CaptureEvents {
            context: null(),
            started: began,
            progressed: moved,
            completed,
            failed: capture_failed,
            sequence_ended,
            sequence_stopped,
            lost,
        };
        let session = SessionEvents {
            context: null(),
            closed: unheard,
            ready: unheard,
            active: unheard,
        };
        // SAFETY: each step uses what the one before made, and dropping frees whatever there is by then.
        unsafe {
            match ACameraManager_openCamera(
                running._manager.0,
                camera.id.as_ptr(),
                &device,
                &mut running.device,
            ) {
                0 => {}
                PERMISSION_DENIED => return Err(Error::Denied),
                _ => return Err(Error::Unavailable),
            }
            let is_running = ACaptureSessionOutputContainer_create(&mut running.outputs) == 0
                && ACaptureSessionOutput_create(window, &mut running.output) == 0
                && ACaptureSessionOutputContainer_add(running.outputs, running.output) == 0
                && ACameraDevice_createCaptureSession(
                    running.device,
                    running.outputs,
                    &session,
                    &mut running.session,
                ) == 0
                && ACameraDevice_createCaptureRequest(
                    running.device,
                    FOR_RECORDING,
                    &mut running.request,
                ) == 0
                && ACameraOutputTarget_create(window, &mut running.target) == 0
                && ACaptureRequest_addTarget(running.request, running.target) == 0
                && ACameraCaptureSession_setRepeatingRequest(
                    running.session,
                    (&raw const events).cast(),
                    1,
                    &mut running.request,
                    null_mut(),
                ) == 0;
            if is_running {
                Ok(running)
            } else {
                Err(Error::Unavailable)
            }
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        // SAFETY: these are this one's own, and closing the device waits for its last event.
        unsafe {
            if !self.session.is_null() {
                ACameraCaptureSession_close(self.session);
            }
            if !self.device.is_null() {
                ACameraDevice_close(self.device);
            }
            if !self.request.is_null() {
                ACaptureRequest_free(self.request);
            }
            if !self.target.is_null() {
                ACameraOutputTarget_free(self.target);
            }
            if !self.outputs.is_null() {
                ACaptureSessionOutputContainer_free(self.outputs);
            }
            if !self.output.is_null() {
                ACaptureSessionOutput_free(self.output);
            }
        }
    }
}

fn picture(image: &Image, quarters: u8, mirrored: bool) -> Option<Picture> {
    let size = (
        usize::try_from(image.width().ok()?).ok()?,
        usize::try_from(image.height().ok()?).ok()?,
    );
    let row = |plane| usize::try_from(image.plane_row_stride(plane).ok()?).ok();
    let yuv = Yuv {
        size,
        y: (image.plane_data(0).ok()?, row(0)?),
        u: image.plane_data(1).ok()?,
        v: image.plane_data(2).ok()?,
        colors: (
            row(1)?,
            usize::try_from(image.plane_pixel_stride(1).ok()?).ok()?,
        ),
    };
    yuv.upright(quarters, mirrored)
}

static SEEN: [std::sync::atomic::AtomicU32; 5] =
    [const { std::sync::atomic::AtomicU32::new(0) }; 5];

extern "C" fn began(_: *const c_void, _: Pointer, _: *const c_void, _time: i64) {
    SEEN[0].fetch_add(1, Ordering::Relaxed);
}
extern "C" fn moved(_: *const c_void, _: Pointer, _: Pointer, _: *const c_void) {}
extern "C" fn completed(_: *const c_void, _: Pointer, _: Pointer, _: *const c_void) {
    SEEN[1].fetch_add(1, Ordering::Relaxed);
}
extern "C" fn capture_failed(_: *const c_void, _: Pointer, _: Pointer, _: *const c_void) {
    SEEN[2].fetch_add(1, Ordering::Relaxed);
}
extern "C" fn sequence_ended(_: *const c_void, _: Pointer, _: c_int, _: i64) {
    SEEN[3].fetch_add(1, Ordering::Relaxed);
}
extern "C" fn sequence_stopped(_: *const c_void, _: Pointer, _: c_int) {
    SEEN[3].fetch_add(100, Ordering::Relaxed);
}
extern "C" fn lost(_: *const c_void, _: Pointer, _: Pointer, _: Pointer, _: i64) {
    SEEN[4].fetch_add(1, Ordering::Relaxed);
}

#[repr(C)]
struct CaptureEvents {
    context: *const c_void,
    started: extern "C" fn(*const c_void, Pointer, *const c_void, i64),
    progressed: extern "C" fn(*const c_void, Pointer, Pointer, *const c_void),
    completed: extern "C" fn(*const c_void, Pointer, Pointer, *const c_void),
    failed: extern "C" fn(*const c_void, Pointer, Pointer, *const c_void),
    sequence_ended: extern "C" fn(*const c_void, Pointer, c_int, i64),
    sequence_stopped: extern "C" fn(*const c_void, Pointer, c_int),
    lost: extern "C" fn(*const c_void, Pointer, Pointer, Pointer, i64),
}

fn tell(text: &str) {
    #[link(name = "log")]
    unsafe extern "C" {
        fn __android_log_write(level: c_int, tag: *const c_char, text: *const c_char) -> c_int;
    }
    let text = CString::new(text).unwrap_or_default();
    // SAFETY: both texts end with a zero.
    unsafe { __android_log_write(4, c"clips".as_ptr(), text.as_ptr()) };
}

/// The front camera's pictures show what a mirror would.
pub fn run(front: bool, side: u32, frames: &Frames, started: &Sender<Result<()>>) {
    if !java::allowed("CAMERA") {
        let _ = started.send(Err(Error::Denied));
        return;
    }
    let open = || {
        let manager = Manager::new().ok_or(Error::Unavailable)?;
        let camera = manager.camera(front).ok_or(Error::Unavailable)?;
        let running = Running::start(manager, &camera, side)?;
        Ok((camera, running))
    };
    let (camera, mut running) = match open() {
        Ok(open) => open,
        Err(problem) => {
            let _ = started.send(Err(problem));
            return;
        }
    };
    let _ = started.send(Ok(()));

    let quarters = || match camera.facing {
        Some(FACING_FRONT) => camera.turned + java::screen_turned(),
        Some(FACING_BACK) => camera.turned + 4 - java::screen_turned(),
        _ => 0,
    };
    let (mut turned, mut looked) = (quarters(), Instant::now());
    let (mut last, mut count, mut told) = (Instant::now(), 0, 0);
    while !frames.has_ended() && !running.is_gone.load(Ordering::Relaxed) {
        if looked.elapsed() > Duration::from_millis(500) {
            let asked = Instant::now();
            (turned, looked) = (quarters(), Instant::now());
            if asked.elapsed() > Duration::from_millis(60) {
                tell(&format!("the screen's turn took {:?}", asked.elapsed()));
            }
        }
        match running.reader.acquire_latest_image() {
            Ok(AcquireResult::Image(image)) => {
                count += 1;
                if last.elapsed() > Duration::from_millis(250) || count < 8 {
                    tell(&format!(
                        "picture {count} after {:?}, stamped {:?}",
                        last.elapsed(),
                        image.timestamp().ok()
                    ));
                }
                last = Instant::now();
                told = 0;
                let mirrored = camera.facing == Some(FACING_FRONT);
                if let Some(picture) = picture(&image, turned % 4, mirrored) {
                    frames.give(shrunk(picture, side));
                }
            }
            _ if last.elapsed() > STALL => {
                let asked = Instant::now();
                drop(running);
                let closed = asked.elapsed();
                let Ok((_, again)) = open() else {
                    tell("does not open again");
                    break;
                };
                tell(&format!(
                    "closed after {closed:?}, open again after {:?}",
                    asked.elapsed()
                ));
                (running, last, told) = (again, Instant::now(), 0);
            }
            other => {
                let step = last.elapsed().as_millis() / 700;
                if step > told {
                    told = step;
                    let more = running
                        .reader
                        .acquire_next_image()
                        .map(|got| matches!(got, AcquireResult::Image(_)));
                    tell(&format!(
                        "nothing for {:?} after {count} pictures: {}, next {more:?}, gone {}, started, completed, failed, ended, lost {SEEN:?}",
                        last.elapsed(),
                        match other {
                            Err(problem) => format!("{problem:?}"),
                            Ok(AcquireResult::MaxImagesAcquired) => "too many held".into(),
                            _ => "no picture".into(),
                        },
                        running.is_gone.load(Ordering::Relaxed),
                    ));
                }
                std::thread::sleep(Duration::from_millis(4));
            }
        }
    }
    frames.end();
}
