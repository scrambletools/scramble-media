use crate::Picture;

/// A camera's picture: brightness, and two colors at half the size.
pub struct Yuv<'a> {
    pub size: (usize, usize),
    pub y: (&'a [u8], usize),
    pub u: &'a [u8],
    pub v: &'a [u8],
    /// The bytes from one color row to the next, and from one color to the next.
    pub colors: (usize, usize),
}

impl Yuv<'_> {
    /// Turned clockwise by so many quarters, then as in a mirror if asked.
    pub fn upright(&self, quarters: u8, mirrored: bool) -> Option<Picture> {
        let (width, height) = self.size;
        let (right, bottom) = (width.checked_sub(1)?, height.checked_sub(1)?);
        let on_its_side = quarters % 2 == 1;
        let (across, down) = if on_its_side {
            (height, width)
        } else {
            (width, height)
        };
        let mut pixels = Vec::with_capacity(across * down * 4);
        for row in 0..down {
            for column in 0..across {
                let column = if mirrored {
                    across - 1 - column
                } else {
                    column
                };
                let (x, y) = match quarters % 4 {
                    0 => (column, row),
                    1 => (row, bottom - column),
                    2 => (right - column, bottom - row),
                    _ => (right - row, column),
                };
                let color = y / 2 * self.colors.0 + x / 2 * self.colors.1;
                let light = i32::from(*self.y.0.get(y * self.y.1 + x)?);
                let u = i32::from(*self.u.get(color)?) - 128;
                let v = i32::from(*self.v.get(color)?) - 128;
                let shade = |change: i32| (light + (change >> 10)).clamp(0, 255) as u8;
                pixels.extend_from_slice(&[
                    shade(1436 * v),
                    shade(-352 * u - 731 * v),
                    shade(1815 * u),
                    255,
                ]);
            }
        }
        Some(Picture {
            width: across as u32,
            height: down as u32,
            pixels,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_turns_and_mirrors() {
        let grey = [128; 2];
        let light = [1, 2, 3, 4, 9, 9, 5, 6, 7, 8, 9, 9];
        let picture = Yuv {
            size: (4, 2),
            y: (&light, 6),
            u: &grey,
            v: &grey,
            colors: (2, 1),
        };
        let shades = |quarters, mirrored| {
            let picture = picture.upright(quarters, mirrored).unwrap();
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
    fn colors_come_out_right() {
        let light = [76; 4];
        let red = Yuv {
            size: (2, 2),
            y: (&light, 2),
            u: &[85],
            v: &[255],
            colors: (1, 1),
        };
        let pixels = red.upright(0, false).unwrap().pixels;
        assert!(
            pixels[0] > 250 && pixels[1] < 5 && pixels[2] < 5,
            "{pixels:?}"
        );
        let short = Yuv {
            size: (4, 4),
            ..red
        };
        assert_eq!(short.upright(0, false), None);
    }
}
