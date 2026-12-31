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
    let (width, height) = (size.0 as usize, size.1 as usize);
    let (across, down) = if quarters % 2 == 1 {
        (height, width)
    } else {
        (width, height)
    };
    with_rows(buffer, CVPixelBufferLockFlags::ReadOnly, |rows, row| {
        let mut pixels = Vec::with_capacity(across * down * 4);
        for y in 0..down {
            for x in 0..across {
                let x = if mirrored { across - 1 - x } else { x };
                let (x, y) = match quarters % 4 {
                    0 => (x, y),
                    1 => (y, height - 1 - x),
                    2 => (width - 1 - x, height - 1 - y),
                    _ => (width - 1 - y, x),
                };
                let at = y * from_height / height * row + x * from_width / width * 4;
                pixels.extend_from_slice(&[rows[at + 2], rows[at + 1], rows[at], 255]);
            }
        }
        Picture {
            width: across as u32,
            height: down as u32,
            pixels,
        }
    })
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
