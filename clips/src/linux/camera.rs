use crate::frames::{Frames, shrunk};
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::mpsc::Sender;

use crate::{Error, Picture, Result};

// From linux/videodev2.h.
const CAPTURE: u32 = 1;
const MAPPED: u32 = 1;
const CAN_CAPTURE: u32 = 0x0000_0001;
const CAN_STREAM: u32 = 0x0400_0000;
/// No camera has pictures longer than this.
const LARGEST: u32 = 8192;
const YUYV: u32 = u32::from_le_bytes(*b"YUYV");
/// Up to here a camera sends plain pictures in time.
const PLAIN_SIDE: u32 = 640;
const MJPEG: u32 = u32::from_le_bytes(*b"MJPG");

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Capability {
    driver: [u8; 16],
    card: [u8; 32],
    bus: [u8; 32],
    version: u32,
    capabilities: u32,
    device: u32,
    reserved: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Format {
    kind: u32,
    _aligned: u32,
    width: u32,
    height: u32,
    pixels: u32,
    field: u32,
    row_bytes: u32,
    size: u32,
    rest: [u32; 44],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct BufferRequest {
    count: u32,
    kind: u32,
    memory: u32,
    capabilities: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Buffer {
    index: u32,
    kind: u32,
    used: u32,
    flags: u32,
    field: u32,
    _aligned: u32,
    time: [u64; 2],
    timecode: [u32; 4],
    sequence: u32,
    memory: u32,
    offset: u64,
    length: u32,
    reserved: u32,
    request: u32,
    _end: u32,
}

const fn request<Value>(takes: bool, gives: bool, number: u32) -> u32 {
    ((takes as u32) << 30)
        | ((gives as u32) << 31)
        | ((size_of::<Value>() as u32) << 16)
        | ((b'V' as u32) << 8)
        | number
}

const QUERY: u32 = request::<Capability>(false, true, 0);
const SET_FORMAT: u32 = request::<Format>(true, true, 5);
const REQUEST_BUFFERS: u32 = request::<BufferRequest>(true, true, 8);
const QUERY_BUFFER: u32 = request::<Buffer>(true, true, 9);
const QUEUE: u32 = request::<Buffer>(true, true, 15);
const TAKE: u32 = request::<Buffer>(true, true, 17);
const START: u32 = request::<i32>(true, false, 18);
const STOP: u32 = request::<i32>(true, false, 19);
const TRY_FORMAT: u32 = request::<Format>(true, true, 64);

fn ask<Value>(device: &File, request: u32, value: &mut Value) -> io::Result<()> {
    loop {
        if unsafe { libc::ioctl(device.as_raw_fd(), request as _, value as *mut Value) } >= 0 {
            return Ok(());
        }
        let problem = io::Error::last_os_error();
        if problem.kind() != io::ErrorKind::Interrupted {
            return Err(problem);
        }
    }
}

struct Mapped {
    start: *mut libc::c_void,
    length: usize,
}

impl Mapped {
    fn new(device: &File, buffer: &Buffer) -> io::Result<Self> {
        let length = buffer.length as usize;
        let start = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                device.as_raw_fd(),
                buffer.offset as _,
            )
        };
        if start == libc::MAP_FAILED {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self { start, length })
        }
    }

    fn bytes(&self, used: usize) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.start.cast(), used.min(self.length)) }
    }
}

impl Drop for Mapped {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.start, self.length) };
    }
}

struct Running {
    memory: Vec<Mapped>,
    device: File,
    width: u32,
    height: u32,
    row_bytes: usize,
    pixels: u32,
}

fn format_of(device: &File, side: u32, how: u32) -> io::Result<Format> {
    let mut found = Capability::default();
    ask(device, QUERY, &mut found)?;
    if found.device & (CAN_CAPTURE | CAN_STREAM) != CAN_CAPTURE | CAN_STREAM {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let (kinds, height) = if side > PLAIN_SIDE {
        ([MJPEG, YUYV], side * 9 / 16)
    } else {
        ([YUYV, MJPEG], side * 3 / 4)
    };
    let format = kinds.into_iter().find_map(|pixels| {
        let mut format = Format {
            kind: CAPTURE,
            _aligned: 0,
            width: side,
            height,
            pixels,
            field: 0,
            row_bytes: 0,
            size: 0,
            rest: [0; 44],
        };
        ask(device, how, &mut format).ok()?;
        (format.pixels == pixels).then_some(format)
    });
    format.ok_or_else(|| io::ErrorKind::Unsupported.into())
}

impl Running {
    fn start(device: File, side: u32) -> io::Result<Self> {
        let format = format_of(&device, side, SET_FORMAT)?;
        let mut wanted = BufferRequest {
            count: 4,
            kind: CAPTURE,
            memory: MAPPED,
            ..Default::default()
        };
        ask(&device, REQUEST_BUFFERS, &mut wanted)?;
        let mut memory = Vec::new();
        for index in 0..wanted.count {
            let mut buffer = Buffer {
                index,
                kind: CAPTURE,
                memory: MAPPED,
                ..Default::default()
            };
            ask(&device, QUERY_BUFFER, &mut buffer)?;
            memory.push(Mapped::new(&device, &buffer)?);
            ask(&device, QUEUE, &mut buffer)?;
        }
        ask(&device, START, &mut (CAPTURE as i32))?;
        Ok(Self {
            memory,
            device,
            width: format.width,
            height: format.height,
            row_bytes: format.row_bytes as usize,
            pixels: format.pixels,
        })
    }

    fn next(&self) -> io::Result<Option<Picture>> {
        let mut waiting = libc::pollfd {
            fd: self.device.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&mut waiting, 1, 250) } <= 0 {
            return Ok(None);
        }
        let mut buffer = Buffer {
            kind: CAPTURE,
            memory: MAPPED,
            ..Default::default()
        };
        match ask(&self.device, TAKE, &mut buffer) {
            Err(problem) if problem.kind() == io::ErrorKind::WouldBlock => return Ok(None),
            answered => answered?,
        }
        let frame = self
            .memory
            .get(buffer.index as usize)
            .and_then(|memory| self.read(memory.bytes(buffer.used as usize)));
        ask(&self.device, QUEUE, &mut buffer)?;
        Ok(frame)
    }

    fn read(&self, bytes: &[u8]) -> Option<Picture> {
        if self.pixels == MJPEG {
            let picture = image::load_from_memory_with_format(bytes, image::ImageFormat::Jpeg)
                .ok()?
                .to_rgba8();
            return Some(Picture {
                width: picture.width(),
                height: picture.height(),
                pixels: picture.into_raw(),
            });
        }
        let pixels = from_yuyv(
            bytes,
            self.width as usize,
            self.height as usize,
            self.row_bytes,
        )?;
        Some(Picture {
            width: self.width,
            height: self.height,
            pixels,
        })
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = ask(&self.device, STOP, &mut (CAPTURE as i32));
    }
}

fn from_yuyv(bytes: &[u8], width: usize, height: usize, row_bytes: usize) -> Option<Vec<u8>> {
    let row_bytes = row_bytes.max(width * 2);
    if bytes.len() < row_bytes * (height - 1) + width * 2 {
        return None;
    }
    let mut pixels = Vec::with_capacity(width * height * 4);
    for row in bytes.chunks(row_bytes).take(height) {
        for pair in row[..width * 2].as_chunks::<4>().0 {
            let (blue, red) = (i32::from(pair[1]) - 128, i32::from(pair[3]) - 128);
            for brightness in [pair[0], pair[2]] {
                let light = 298 * (i32::from(brightness) - 16) + 128;
                let parts = [
                    light + 409 * red,
                    light - 100 * blue - 208 * red,
                    light + 516 * blue,
                ];
                pixels.extend(parts.map(|part| (part >> 8).clamp(0, 255) as u8));
                pixels.push(255);
            }
        }
    }
    Some(pixels)
}

fn cameras() -> Vec<u32> {
    let mut names: Vec<u32> = std::fs::read_dir("/dev")
        .map(|files| {
            files
                .flatten()
                .filter_map(|file| {
                    file.file_name()
                        .to_str()?
                        .strip_prefix("video")?
                        .parse()
                        .ok()
                })
                .collect()
        })
        .unwrap_or_default();
    names.sort_unstable();
    names
}

fn device(name: u32) -> io::Result<File> {
    File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(format!("/dev/video{name}"))
}

pub fn largest(_front: bool) -> Option<(u32, u32)> {
    cameras().into_iter().find_map(|name| {
        let format = format_of(&device(name).ok()?, LARGEST, TRY_FORMAT).ok()?;
        Some((format.width, format.height))
    })
}

fn open(side: u32) -> Result<Running> {
    let names = cameras();
    let mut why = Error::Unavailable;
    for name in names {
        match device(name).and_then(|device| Running::start(device, side)) {
            Ok(running) => return Ok(running),
            Err(problem) if problem.kind() == io::ErrorKind::PermissionDenied => {
                why = Error::Denied
            }
            Err(_) => {}
        }
    }
    Err(why)
}

pub fn run(_front: bool, side: u32, frames: &Frames, started: &Sender<Result<()>>) {
    let running = match open(side) {
        Ok(running) => running,
        Err(problem) => {
            let _ = started.send(Err(problem));
            return;
        }
    };
    let _ = started.send(Ok(()));
    while !frames.has_ended() {
        match running.next() {
            Ok(Some(frame)) => frames.give(shrunk(frame, side)),
            Ok(None) => {}
            Err(_) => return frames.end(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_match_the_kernel() {
        assert_eq!(
            [QUERY, SET_FORMAT, REQUEST_BUFFERS, QUERY_BUFFER],
            [0x8068_5600, 0xc0d0_5605, 0xc014_5608, 0xc058_5609]
        );
        assert_eq!(
            [QUEUE, TAKE, START, STOP],
            [0xc058_560f, 0xc058_5611, 0x4004_5612, 0x4004_5613]
        );
        assert_eq!(
            (
                std::mem::offset_of!(Buffer, memory),
                std::mem::offset_of!(Buffer, offset),
                std::mem::offset_of!(Buffer, length)
            ),
            (60, 64, 72)
        );
    }

    #[test]
    fn colours_come_out_right() {
        let picture = [235, 128, 16, 128, 0, 0, 81, 90, 81, 240, 0, 0];
        let pixels = from_yuyv(&picture, 2, 2, 6).unwrap();
        assert_eq!(pixels[..8], [255, 255, 255, 255, 0, 0, 0, 255]);
        assert!(
            pixels[8] > 250 && pixels[9] < 5 && pixels[10] < 5,
            "{pixels:?}"
        );
        assert!(from_yuyv(&picture[..8], 2, 2, 6).is_none());
    }
}
