use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use ndk::media::image_reader::{AcquireResult, Image, ImageFormat, ImageReader};
use ndk::native_window::NativeWindow;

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

#[repr(C)]
struct CameraEvents {
    context: *const c_void,
    free: extern "C" fn(*const c_void, *const c_char),
    taken: extern "C" fn(*const c_void, *const c_char),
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
    fn ACameraManager_registerAvailabilityCallback(
        manager: Pointer,
        events: *const CameraEvents,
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
const FOR_THE_CHIP: i32 = 0x22;
const YUV_420_888: i32 = 0x23;
/// A camera that gives nothing for so long is opened again.
const STALL: Duration = Duration::from_secs(3);
const LOOK: Duration = Duration::from_millis(500);

pub struct Placed {
    id: CString,
    facing: Option<u8>,
    /// The quarters by which the sensor stands turned in the device.
    turned: u8,
    /// The sizes that can be read, and those the graphics chip takes.
    sizes: [Vec<(i32, i32)>; 2],
}

impl Placed {
    /// The camera on that side, or whichever there is.
    pub fn find(front: bool) -> Result<Self> {
        if !java::allowed("CAMERA") {
            return Err(Error::Denied);
        }
        let manager = Manager::new().ok_or(Error::Unavailable)?;
        manager.camera(front).ok_or(Error::Unavailable)
    }

    pub fn is_front(&self) -> bool {
        self.facing == Some(FACING_FRONT)
    }

    /// The size nearest to a side in the shape of videos.
    pub fn video_size(&self, side: u32) -> Option<(i32, i32)> {
        nearest(&self.sizes[1], side, VIDEO)
    }

    /// The quarters by which the screen is turned, where that matters to the camera.
    pub fn screen(&self) -> u8 {
        match self.facing {
            Some(FACING_FRONT | FACING_BACK) => java::screen_turned(),
            _ => 0,
        }
    }

    /// The quarters by which its pictures are turned clockwise to stand upright.
    pub fn quarters(&self, screen: u8) -> u8 {
        let quarters = match self.facing {
            Some(FACING_FRONT) => self.turned + screen,
            Some(FACING_BACK) => self.turned + 4 - screen,
            _ => 0,
        };
        quarters % 4
    }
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
                let sizes = [YUV_420_888, FOR_THE_CHIP].map(|kind| {
                    let Some(entry) = entry(STREAM_CONFIGURATIONS) else {
                        return Vec::new();
                    };
                    let values =
                        std::slice::from_raw_parts(entry.data.cast::<i32>(), entry.count as usize);
                    values
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .filter(|of| of[0] == kind && of[3] == 0)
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

const PHOTO: (i32, i32) = (4, 3);
const VIDEO: (i32, i32) = (16, 9);

fn is_shaped((width, height): (i32, i32), shape: (i32, i32)) -> bool {
    width * shape.1 == height * shape.0
}

pub fn largest(front: bool) -> Option<(u32, u32)> {
    let [sizes, _] = Manager::new()?.camera(front)?.sizes;
    let area = |&(width, height): &(i32, i32)| width * height;
    let usual = sizes
        .iter()
        .copied()
        .filter(|&size| is_shaped(size, PHOTO))
        .max_by_key(area);
    let (width, height) = usual.or_else(|| sizes.into_iter().max_by_key(area))?;
    Some((width as u32, height as u32))
}

fn nearest(sizes: &[(i32, i32)], side: u32, shape: (i32, i32)) -> Option<(i32, i32)> {
    let side = side as i32;
    sizes.iter().copied().min_by_key(|&(width, height)| {
        let longer = width.max(height);
        (
            longer > side,
            longer < side * 3 / 4,
            !is_shaped((width, height), shape),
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

struct Running {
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
    fn start(camera: &Placed, window: &NativeWindow) -> Result<Self> {
        let window = window.ptr().as_ptr().cast();
        let mut running = Self {
            session: null_mut(),
            request: null_mut(),
            target: null_mut(),
            output: null_mut(),
            outputs: null_mut(),
            device: null_mut(),
            is_gone: Box::default(),
            _manager: Manager::new().ok_or(Error::Unavailable)?,
        };
        let device = DeviceEvents {
            context: &*running.is_gone,
            disconnected,
            failed: device_failed,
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
                    null(),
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

static FREE: Mutex<Vec<CString>> = Mutex::new(Vec::new());

extern "C" fn freed(_context: *const c_void, id: *const c_char) {
    // SAFETY: the system gives a name that ends with a zero.
    let id = unsafe { CStr::from_ptr(id) }.to_owned();
    let mut free = FREE.lock().unwrap_or_else(PoisonError::into_inner);
    if !free.contains(&id) {
        free.push(id);
    }
}

extern "C" fn taken(_context: *const c_void, id: *const c_char) {
    // SAFETY: the system gives a name that ends with a zero.
    let id = unsafe { CStr::from_ptr(id) };
    let mut free = FREE.lock().unwrap_or_else(PoisonError::into_inner);
    free.retain(|one| one.as_c_str() != id);
}

/// Opening a camera that another app uses would take it away from that app.
fn is_free(id: &CStr) -> bool {
    static IS_HEARD: OnceLock<bool> = OnceLock::new();
    let is_heard = IS_HEARD.get_or_init(|| {
        let Some(manager) = Manager::new() else {
            return false;
        };
        let events = CameraEvents {
            context: null(),
            free: freed,
            taken,
        };
        // SAFETY: the system copies the events, and the manager stays as long as the process.
        let status = unsafe { ACameraManager_registerAvailabilityCallback(manager.0, &events) };
        // Android 11 and older tell nothing before the manager is asked for something.
        manager.cameras();
        std::mem::forget(manager);
        status == 0
    });
    let free = FREE.lock().unwrap_or_else(PoisonError::into_inner);
    !is_heard || free.iter().any(|one| one.as_c_str() == id)
}

pub struct Feed {
    running: Option<Running>,
    window: NativeWindow,
    pub camera: Placed,
    pub screen: u8,
    comes_back: bool,
    looked: Instant,
    last: Instant,
}

impl Feed {
    /// With `comes_back` it opens the camera again after another app has used it or this one was off the screen.
    pub fn open(camera: Placed, window: NativeWindow, comes_back: bool) -> Result<Self> {
        Ok(Self {
            running: Some(Running::start(&camera, &window)?),
            window,
            screen: camera.screen(),
            camera,
            comes_back,
            looked: Instant::now(),
            last: Instant::now(),
        })
    }

    /// Whether the camera is on. `came` says whether there was a picture just now.
    pub fn goes_on(&mut self, came: bool) -> bool {
        let looks = self.looked.elapsed() > LOOK;
        if looks {
            (self.screen, self.looked) = (self.camera.screen(), Instant::now());
        }
        if came {
            self.last = Instant::now();
        }
        let opens = match &self.running {
            Some(running) => {
                let is_gone = running.is_gone.load(Ordering::Relaxed);
                let is_lost = is_gone || looks && !java::is_shown();
                let is_stalled = self.last.elapsed() > STALL;
                if is_lost || is_stalled {
                    self.running = None;
                }
                is_stalled && !is_lost
            }
            None => looks && self.comes_back && java::is_shown() && is_free(&self.camera.id),
        };
        if opens {
            self.running = Running::start(&self.camera, &self.window).ok();
            self.last = Instant::now();
        }
        self.running.is_some()
    }
}

/// The front camera's pictures show what a mirror would.
pub fn run(front: bool, side: u32, frames: &Frames, started: &Sender<Result<()>>) {
    let open = || {
        let camera = Placed::find(front)?;
        let size = nearest(&camera.sizes[0], side, PHOTO).ok_or(Error::Unavailable)?;
        let reader = ImageReader::new(size.0, size.1, ImageFormat::YUV_420_888, 3)
            .map_err(|_| Error::Unavailable)?;
        let window = reader.window().map_err(|_| Error::Unavailable)?;
        Ok((Feed::open(camera, window, true)?, reader))
    };
    let (mut feed, reader) = match open() {
        Ok(open) => open,
        Err(problem) => {
            let _ = started.send(Err(problem));
            return;
        }
    };
    let _ = started.send(Ok(()));

    let mut came = false;
    while !frames.has_ended() {
        if !feed.goes_on(came) {
            came = false;
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        let image = reader.acquire_latest_image();
        came = matches!(image, Ok(AcquireResult::Image(_)));
        let Ok(AcquireResult::Image(image)) = image else {
            std::thread::sleep(Duration::from_millis(4));
            continue;
        };
        let quarters = feed.camera.quarters(feed.screen);
        if let Some(picture) = picture(&image, quarters, feed.camera.is_front()) {
            frames.give(shrunk(picture, side));
        }
    }
}
