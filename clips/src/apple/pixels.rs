use std::ffi::c_void;

use objc2_core_foundation::CFString;
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow,
    CVPixelBufferGetHeight, CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress,
    CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVPixelBufferHeightKey,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelBufferWidthKey, kCVPixelFormatType_32BGRA,
};
use objc2_foundation::NSString;

use super::{Values, number, values};
use crate::Picture;

#[repr(C)]
struct Rows {
    start: *mut c_void,
    height: usize,
    width: usize,
    row: usize,
}

#[link(name = "Accelerate", kind = "framework")]
unsafe extern "C" {
    fn vImageScale_ARGB8888(
        from: *const Rows,
        to: *const Rows,
        room: *mut c_void,
        flags: u32,
    ) -> isize;
    fn vImageRotate90_ARGB8888(
        from: *const Rows,
        to: *const Rows,
        quarters: u8,
        behind: *const u8,
        flags: u32,
    ) -> isize;
    fn vImageHorizontalReflect_ARGB8888(from: *const Rows, to: *const Rows, flags: u32) -> isize;
    fn vImagePermuteChannels_ARGB8888(
        from: *const Rows,
        to: *const Rows,
        order: *const u8,
        flags: u32,
    ) -> isize;
}

/// A picture on its way through several steps.
struct Steps {
    held: Vec<u8>,
    seen: Rows,
}

impl Steps {
    fn step(
        &mut self,
        (width, height): (usize, usize),
        run: impl FnOnce(*const Rows, *const Rows) -> isize,
    ) -> Option<()> {
        let mut pixels = vec![0; width * height * 4];
        let to = Rows {
            start: pixels.as_mut_ptr().cast(),
            height,
            width,
            row: width * 4,
        };
        if run(&self.seen, &to) != 0 {
            return None;
        }
        (self.held, self.seen) = (pixels, to);
        Some(())
    }
}

/// Asks for pictures as rows of blue, green, red and opacity.
pub fn wanted(size: Option<(u32, u32)>) -> Values {
    // SAFETY: Core Video's names never change.
    let names = unsafe {
        [
            kCVPixelBufferPixelFormatTypeKey,
            kCVPixelBufferWidthKey,
            kCVPixelBufferHeightKey,
        ]
    };
    let [format, width, height] = names.map(as_text);
    let kind = number(kCVPixelFormatType_32BGRA);
    let Some(size) = size else {
        return values(&[(format, &kind)]);
    };
    values(&[
        (format, &kind),
        (width, &number(size.0)),
        (height, &number(size.1)),
    ])
}

/// Core Foundation's strings are Foundation's too.
fn as_text(name: &CFString) -> &NSString {
    // SAFETY: both name the same object.
    unsafe { &*std::ptr::from_ref(name).cast() }
}

fn with_rows<T>(
    buffer: &CVPixelBuffer,
    flags: CVPixelBufferLockFlags,
    run: impl FnOnce(&mut [u8], usize) -> T,
) -> Option<T> {
    // SAFETY: the memory is read and written only while it is locked, and is as long as its rows.
    unsafe {
        if CVPixelBufferLockBaseAddress(buffer, flags) != 0 {
            return None;
        }
        let start = CVPixelBufferGetBaseAddress(buffer).cast::<u8>();
        let row = CVPixelBufferGetBytesPerRow(buffer);
        let result = (!start.is_null()).then(|| {
            run(
                std::slice::from_raw_parts_mut(start, row * CVPixelBufferGetHeight(buffer)),
                row,
            )
        });
        CVPixelBufferUnlockBaseAddress(buffer, flags);
        result
    }
}

/// A picture of the system's in this size, turned clockwise by so many quarters, then as in a mirror if asked.
pub fn picture(
    buffer: &CVPixelBuffer,
    size: (u32, u32),
    quarters: u8,
    mirrored: bool,
) -> Option<Picture> {
    let (from_width, from_height) = (
        CVPixelBufferGetWidth(buffer),
        CVPixelBufferGetHeight(buffer),
    );
    let size = (size.0 as usize, size.1 as usize);
    let upright = if quarters % 2 == 1 {
        (size.1, size.0)
    } else {
        size
    };
    with_rows(buffer, CVPixelBufferLockFlags::ReadOnly, |rows, row| {
        let mut steps = Steps {
            held: Vec::new(),
            seen: Rows {
                start: rows.as_mut_ptr().cast(),
                height: from_height,
                width: from_width,
                row,
            },
        };
        // SAFETY: every step reads what the one before made and fills all of its own.
        unsafe {
            if size != (from_width, from_height) {
                steps.step(size, |from, to| {
                    vImageScale_ARGB8888(from, to, std::ptr::null_mut(), 0)
                })?;
            }
            if !quarters.is_multiple_of(4) {
                // The system counts these the other way round.
                let turns = 4 - quarters % 4;
                steps.step(upright, |from, to| {
                    vImageRotate90_ARGB8888(from, to, turns, [0; 4].as_ptr(), 0)
                })?;
            }
            if mirrored {
                steps.step(upright, |from, to| {
                    vImageHorizontalReflect_ARGB8888(from, to, 0)
                })?;
            }
            steps.step(upright, |from, to| {
                vImagePermuteChannels_ARGB8888(from, to, [2, 1, 0, 3].as_ptr(), 0)
            })?;
        }
        Some(Picture {
            width: upright.0 as u32,
            height: upright.1 as u32,
            pixels: steps.held,
        })
    })
    .flatten()
}

/// Copies a picture into one of the system's of the same size.
pub fn copy(picture: &Picture, into: &CVPixelBuffer) -> bool {
    let width = picture.width as usize * 4;
    let is_same = CVPixelBufferGetWidth(into) * 4 == width
        && CVPixelBufferGetHeight(into) == picture.height as usize
        && picture.pixels.len() == width * picture.height as usize;
    let copied = is_same.then(|| {
        with_rows(into, CVPixelBufferLockFlags(0), |rows, row| {
            for (from, to) in picture
                .pixels
                .chunks_exact(width)
                .zip(rows.chunks_exact_mut(row))
            {
                for (from, to) in from
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(to.as_chunks_mut::<4>().0)
                {
                    *to = [from[2], from[1], from[0], 255];
                }
            }
        })
    });
    copied.flatten().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_core_foundation::CFRetained;
    use objc2_core_video::CVPixelBufferCreate;
    use std::ptr::NonNull;

    fn buffer((width, height): (u32, u32), shades: &[u8]) -> CFRetained<CVPixelBuffer> {
        let mut made = std::ptr::null_mut();
        // SAFETY: the buffer is this one's own once it is made.
        let made = unsafe {
            CVPixelBufferCreate(
                None,
                width as usize,
                height as usize,
                kCVPixelFormatType_32BGRA,
                None,
                NonNull::from(&mut made),
            );
            CFRetained::from_raw(NonNull::new(made).unwrap())
        };
        let pixels = shades
            .iter()
            .flat_map(|&shade| [shade, 100, 200, 255])
            .collect();
        assert!(copy(
            &Picture {
                width,
                height,
                pixels
            },
            &made
        ));
        made
    }

    #[test]
    fn a_picture_turns_and_mirrors() {
        let made = buffer((4, 2), &[1, 2, 3, 4, 5, 6, 7, 8]);
        let shades = |quarters, mirrored| {
            let picture = picture(&made, (4, 2), quarters, mirrored).unwrap();
            assert_eq!(picture.pixels[1..4], [100, 200, 255]);
            let shades: Vec<u8> = picture.pixels.iter().step_by(4).copied().collect();
            (picture.width, picture.height, shades)
        };
        assert_eq!(shades(0, false), (4, 2, vec![1, 2, 3, 4, 5, 6, 7, 8]));
        assert_eq!(shades(1, false), (2, 4, vec![5, 1, 6, 2, 7, 3, 8, 4]));
        assert_eq!(shades(2, false), (4, 2, vec![8, 7, 6, 5, 4, 3, 2, 1]));
        assert_eq!(shades(3, false), (2, 4, vec![4, 8, 3, 7, 2, 6, 1, 5]));
        assert_eq!(shades(0, true), (4, 2, vec![4, 3, 2, 1, 8, 7, 6, 5]));
        assert_eq!(shades(1, true), (2, 4, vec![1, 5, 2, 6, 3, 7, 4, 8]));
    }

    #[test]
    fn a_smaller_picture_keeps_every_stripe() {
        let stripes: Vec<u8> = (0..64 * 64)
            .map(|at| if at % 2 == 0 { 0 } else { 240 })
            .collect();
        let small = picture(&buffer((64, 64), &stripes), (32, 32), 0, false).unwrap();
        let middle = small.pixels[(16 * 32 + 16) * 4];
        assert!((100..140).contains(&middle), "{middle}");
    }
}
