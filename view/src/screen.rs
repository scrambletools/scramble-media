use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use iced::{Point, Size, Vector};

/// How much a step of the wheel zooms in.
const STEP: f32 = 1.25;
const MOST: f32 = 16.0;

/// One place that shows a player's pictures, such as a window, and how far it is zoomed in.
#[derive(Debug)]
pub struct Screen {
    pub(crate) id: u64,
    zoom: Zoom,
    fitted: Mutex<Fitted>,
}

impl Default for Screen {
    fn default() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            zoom: Zoom::default(),
            fitted: Mutex::default(),
        }
    }
}

impl Screen {
    pub fn zoom(&self) -> Zoom {
        self.zoom
    }

    /// Fits the picture in again.
    pub fn reset(&mut self) {
        self.zoom = Zoom::default();
    }

    /// Takes up what [`crate::Video::on_zoom`] tells of.
    pub fn change(&mut self, change: ZoomChange) {
        let extent = self.fitted().extent;
        self.zoom = match change {
            ZoomChange::Wheel { steps, pointer } => {
                self.zoom
                    .carried(STEP.powf(steps), pointer, pointer, extent)
            }
            ZoomChange::Drag { moved } => self.zoom.carried(1.0, (0.0, 0.0), moved, extent),
        };
    }

    /// Two fingers resize by `factor` with their middle now `around`, from the widget's corner, after it `moved`.
    pub fn pinch(&mut self, factor: f32, around: Point, moved: Vector) {
        let Fitted { size, extent } = self.fitted();
        let place = |point: Point| {
            (
                point.x / size.width.max(1.0) - 0.5,
                point.y / size.height.max(1.0) - 0.5,
            )
        };
        self.zoom = self
            .zoom
            .carried(factor, place(around - moved), place(around), extent);
    }

    fn fitted(&self) -> Fitted {
        *self.fitted.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Half the picture's size and where its middle is, in clip space.
    pub(crate) fn place(&self, size: Size, extent: (f32, f32)) -> Placed {
        *self.fitted.lock().unwrap_or_else(PoisonError::into_inner) = Fitted { size, extent };
        let zoom = self.zoom.clamped(extent);
        let size = (extent.0 * zoom.scale, extent.1 * zoom.scale);
        Placed {
            size,
            middle: (-2.0 * zoom.center.0 * size.0, 2.0 * zoom.center.1 * size.1),
        }
    }
}

/// The widget as last drawn, and how much of it the fitted picture fills.
#[derive(Debug, Clone, Copy)]
struct Fitted {
    size: Size,
    extent: (f32, f32),
}

impl Default for Fitted {
    fn default() -> Self {
        Self {
            size: Size::new(1.0, 1.0),
            extent: (1.0, 1.0),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placed {
    pub size: (f32, f32),
    pub middle: (f32, f32),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Zoom {
    pub scale: f32,
    /// The picture's point in the middle of the widget, from the picture's own middle, in fractions of it.
    pub center: (f32, f32),
}

impl Default for Zoom {
    fn default() -> Self {
        Self {
            scale: 1.0,
            center: (0.0, 0.0),
        }
    }
}

/// A change to the zoom, in fractions of the widget from its middle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ZoomChange {
    Wheel { steps: f32, pointer: (f32, f32) },
    Drag { moved: (f32, f32) },
}

impl Zoom {
    pub fn is_zoomed(self) -> bool {
        self.scale > 1.0
    }

    /// Zoomed by `factor`, with the picture's point at `from` now at `to`.
    fn carried(self, factor: f32, from: (f32, f32), to: (f32, f32), extent: (f32, f32)) -> Self {
        let scale = (self.scale * factor).clamp(1.0, MOST);
        let center = |center: f32, from: f32, to: f32, extent: f32| {
            center + from / (extent * self.scale) - to / (extent * scale)
        };
        Self {
            scale,
            center: (
                center(self.center.0, from.0, to.0, extent.0),
                center(self.center.1, from.1, to.1, extent.1),
            ),
        }
        .clamped(extent)
    }

    /// Keeps the picture over the widget where it is larger, and in its middle where it is not.
    fn clamped(self, extent: (f32, f32)) -> Self {
        let clamp = |center: f32, extent: f32| {
            let shown = extent * self.scale;
            let most = if shown > 1.0 { 0.5 - 0.5 / shown } else { 0.0 };
            center.clamp(-most, most)
        };
        Self {
            scale: self.scale,
            center: (
                clamp(self.center.0, extent.0),
                clamp(self.center.1, extent.1),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(extent: (f32, f32)) -> Screen {
        let screen = Screen::default();
        screen.place(Size::new(400.0, 200.0), extent);
        screen
    }

    fn wheel(steps: f32, pointer: (f32, f32)) -> ZoomChange {
        ZoomChange::Wheel { steps, pointer }
    }

    /// Where the picture's point, from its middle, shows in the widget, from its middle.
    fn shown_at(screen: &Screen, point: (f32, f32)) -> (f32, f32) {
        let Fitted { size, extent } = screen.fitted();
        let Placed { size, middle } = screen.place(size, extent);
        (
            middle.0 / 2.0 + point.0 * size.0,
            -middle.1 / 2.0 + point.1 * size.1,
        )
    }

    fn close(left: (f32, f32), right: (f32, f32)) -> bool {
        (left.0 - right.0).abs() < 1e-4 && (left.1 - right.1).abs() < 1e-4
    }

    #[test]
    fn zooming_keeps_the_point_under_the_pointer() {
        let extent = (1.0, 0.6);
        let pointer = (0.2, -0.05);
        let mut screen = screen(extent);
        let under = (pointer.0 / extent.0, pointer.1 / extent.1);
        assert!(close(shown_at(&screen, under), pointer));
        screen.change(wheel(3.0, pointer));
        assert!((screen.zoom().scale - STEP.powi(3)).abs() < 1e-4);
        assert!(close(shown_at(&screen, under), pointer));
        let Zoom { scale, center } = screen.zoom();
        let under = (
            center.0 - 0.3 / (extent.0 * scale),
            center.1 + 0.2 / (extent.1 * scale),
        );
        screen.change(wheel(2.0, (-0.3, 0.2)));
        assert!(close(shown_at(&screen, under), (-0.3, 0.2)));
        screen.reset();
        screen.change(wheel(3.0, (0.0, -0.25)));
        assert!(close(shown_at(&screen, (0.0, -0.5)), (0.0, -0.5)));
    }

    #[test]
    fn dragging_moves_the_picture_with_the_pointer() {
        let mut screen = screen((1.0, 0.8));
        let drag = |moved| ZoomChange::Drag { moved };
        screen.change(drag((0.3, 0.3)));
        assert_eq!(screen.zoom(), Zoom::default());
        screen.change(wheel(4.0, (0.0, 0.0)));
        let point = (0.05, -0.02);
        let before = shown_at(&screen, point);
        screen.change(drag((0.1, -0.05)));
        let moved = (before.0 + 0.1, before.1 - 0.05);
        assert!(close(shown_at(&screen, point), moved));
        screen.change(drag((5.0, 5.0)));
        assert!(close(shown_at(&screen, (-0.5, -0.5)), (-0.5, -0.5)));
    }

    #[test]
    fn the_picture_covers_the_widget_while_zoomed() {
        let mut screen = screen((1.0, 1.0));
        screen.change(wheel(4.0, (0.5, 0.5)));
        let Zoom { scale, center } = screen.zoom();
        let edge = 0.5 - 0.5 / scale;
        assert!(close(center, (edge, edge)));
        screen.change(wheel(-10.0, (0.1, 0.1)));
        assert_eq!(screen.zoom(), Zoom::default());
        screen.change(wheel(100.0, (0.0, 0.0)));
        assert_eq!(screen.zoom().scale, MOST);
    }

    #[test]
    fn a_side_that_does_not_fill_the_widget_stays_in_its_middle() {
        let mut screen = screen((0.5, 1.0));
        screen.change(wheel(1.0, (0.3, 0.3)));
        assert_eq!(screen.zoom().center.0, 0.0);
        assert!(screen.zoom().center.1 > 0.0);
    }

    #[test]
    fn two_fingers_carry_what_is_between_them() {
        let mut screen = screen((1.0, 1.0));
        screen.pinch(4.0, Point::new(200.0, 100.0), Vector::ZERO);
        assert!(close(shown_at(&screen, (0.0, 0.0)), (0.0, 0.0)));
        screen.pinch(1.5, Point::new(240.0, 80.0), Vector::new(40.0, -20.0));
        assert_eq!(screen.zoom().scale, 6.0);
        assert!(close(shown_at(&screen, (0.0, 0.0)), (0.1, -0.1)));
    }

    #[test]
    fn each_place_has_its_own_id() {
        assert_ne!(Screen::default().id, Screen::default().id);
    }
}
