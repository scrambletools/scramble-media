//! The sizes a camera on Linux offers, which FFmpeg only logs.
#![allow(unsafe_code)]

use std::fs::File;
use std::os::fd::AsRawFd;

const CAPTURE: u32 = 1;
const DISCRETE: u32 = 1;

#[repr(C)]
#[derive(Default)]
struct FormatAsked {
    index: u32,
    kind: u32,
    flags: u32,
    description: [u8; 32],
    format: u32,
    reserved: [u32; 4],
}

#[repr(C)]
#[derive(Default)]
struct SizeAsked {
    index: u32,
    format: u32,
    kind: u32,
    /// The width and height, or the least, the most and the step of each.
    sides: [u32; 6],
    reserved: [u32; 2],
}

#[repr(C)]
#[derive(Default)]
struct IntervalAsked {
    index: u32,
    format: u32,
    width: u32,
    height: u32,
    kind: u32,
    /// The shortest first, each as a fraction of a second.
    intervals: [u32; 6],
    reserved: [u32; 2],
}

/// A size a camera offers in the pixel format FFmpeg calls `format`, and its most pictures a second.
#[derive(Debug, Clone, PartialEq)]
pub struct Offered {
    pub format: &'static str,
    pub size: (u32, u32),
    pub rate: f64,
}

/// Asks the driver request `number`; false once there are no more.
fn ask<T>(camera: &File, number: u8, asked: &mut T) -> bool {
    let size = std::mem::size_of::<T>() as u64;
    let request = (3 << 30) | (size << 16) | (u64::from(b'V') << 8) | u64::from(number);
    // SAFETY: the request says how long `asked` is, which the driver fills.
    unsafe { libc::ioctl(camera.as_raw_fd(), request as _, asked as *mut T) == 0 }
}

/// What the camera at `path` offers in the formats FFmpeg reads, `most` at most where it takes any size, its compressed pictures first.
pub fn offered(path: &str, most: (u32, u32)) -> Vec<Offered> {
    let Ok(camera) = File::options().read(true).write(true).open(path) else {
        return Vec::new();
    };
    let mut offered = Vec::new();
    for index in 0.. {
        let mut asked = FormatAsked {
            index,
            kind: CAPTURE,
            ..FormatAsked::default()
        };
        if !ask(&camera, 2, &mut asked) {
            break;
        }
        let name = match &asked.format.to_le_bytes() {
            b"MJPG" | b"JPEG" => "mjpeg",
            b"NV12" => "nv12",
            b"YU12" => "yuv420p",
            b"YUYV" => "yuyv422",
            b"UYVY" => "uyvy422",
            _ => continue,
        };
        for index in 0.. {
            let mut sizes = SizeAsked {
                index,
                format: asked.format,
                ..SizeAsked::default()
            };
            if !ask(&camera, 74, &mut sizes) {
                break;
            }
            let size = if sizes.kind == DISCRETE {
                (sizes.sides[0], sizes.sides[1])
            } else {
                let [_, width, _, _, height, _] = sizes.sides;
                (width.min(most.0), height.min(most.1))
            };
            offered.push(Offered {
                format: name,
                size,
                rate: fastest(&camera, asked.format, size),
            });
            if sizes.kind != DISCRETE {
                break;
            }
        }
    }
    offered.sort_by_key(|offered| offered.format != "mjpeg");
    offered
}

/// The most pictures a second at `size`; 30 where the driver doesn't say.
fn fastest(camera: &File, format: u32, (width, height): (u32, u32)) -> f64 {
    let mut most: Option<f64> = None;
    for index in 0.. {
        let mut asked = IntervalAsked {
            index,
            format,
            width,
            height,
            ..IntervalAsked::default()
        };
        if !ask(camera, 75, &mut asked) {
            break;
        }
        let [over, under, ..] = asked.intervals;
        if over > 0 {
            let rate = f64::from(under) / f64::from(over);
            most = Some(most.map_or(rate, |most| most.max(rate)));
        }
        if asked.kind != DISCRETE {
            break;
        }
    }
    most.unwrap_or(30.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_asked_is_as_long_as_linux_has_it() {
        assert_eq!(std::mem::size_of::<FormatAsked>(), 64);
        assert_eq!(std::mem::size_of::<SizeAsked>(), 44);
        assert_eq!(std::mem::size_of::<IntervalAsked>(), 52);
    }

    /// Needs a camera, or the kernel's `vivid` in place of one.
    #[test]
    #[ignore = "needs a camera"]
    fn a_camera_says_what_it_offers() {
        for camera in crate::capture::cameras() {
            let offered = offered(&camera.id, (3840, 2160));
            eprintln!("{}: {offered:?}", camera.name);
            assert!(!offered.is_empty());
        }
    }
}
