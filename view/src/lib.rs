//! An iced widget that shows a player's pictures.
//!
//! It asks the player for the picture due on every frame it draws, so playback runs without the
//! view being built again. The graphics card turns the picture into the screen's colors, and on a
//! Mac or an iPhone reads the decoder's own buffers.

mod draw;
#[cfg(target_vendor = "apple")]
mod metal;
mod screen;

use iced::widget::shader::{self, Action};
use iced::{Element, Event, Fill, Point, Rectangle, keyboard, mouse, touch, window};
use scramble_media::{Player, Transform};

pub use screen::{Screen, Zoom, ZoomChange};

/// How many pixels a trackpad scrolls for a step of the wheel.
const PIXELS_PER_STEP: f32 = 40.0;

/// The player's picture, fitted into the space there is.
pub struct Video<'a, Message> {
    player: &'a Player,
    screen: &'a Screen,
    transform: Transform,
    hides_cursor: bool,
    on_move: Option<Box<dyn Fn() -> Option<Message> + 'a>>,
    on_zoom: Option<Box<dyn Fn(ZoomChange) -> Message + 'a>>,
}

impl<'a, Message> Video<'a, Message> {
    /// Each window that shows the player at the same time needs its own [`Screen`].
    pub fn new(player: &'a Player, screen: &'a Screen) -> Self {
        Self {
            player,
            screen,
            transform: Transform::default(),
            hides_cursor: false,
            on_move: None,
            on_zoom: None,
        }
    }

    /// Turns and flips the picture as an edit does.
    pub fn transform(self, transform: Transform) -> Self {
        Self { transform, ..self }
    }

    /// Hides the cursor over the picture.
    pub fn hide_cursor(self, hides_cursor: bool) -> Self {
        Self {
            hides_cursor,
            ..self
        }
    }

    /// Runs on every move of the pointer, so give a message only when the view has to change.
    pub fn on_move(self, on_move: impl Fn() -> Option<Message> + 'a) -> Self {
        Self {
            on_move: Some(Box::new(on_move)),
            ..self
        }
    }

    /// Zooms by the wheel with the command key and moves the zoomed picture by dragging. Hand each
    /// change to [`Screen::change`].
    pub fn on_zoom(self, on_zoom: impl Fn(ZoomChange) -> Message + 'a) -> Self {
        Self {
            on_zoom: Some(Box::new(on_zoom)),
            ..self
        }
    }

    fn moved(&self) -> Option<Action<Message>> {
        self.on_move.as_ref()?().map(Action::publish)
    }

    fn dragged(&self, held: &mut Held, to: Point, bounds: Rectangle) -> Option<Action<Message>> {
        let from = held.dragging.as_mut()?;
        let moved = (
            (to.x - from.x) / bounds.width.max(1.0),
            (to.y - from.y) / bounds.height.max(1.0),
        );
        *from = to;
        let on_zoom = self.on_zoom.as_ref()?;
        Some(Action::publish(on_zoom(ZoomChange::Drag { moved })))
    }

    fn wheel(
        &self,
        delta: mouse::ScrollDelta,
        pointer: Point,
        bounds: Rectangle,
    ) -> Option<Message> {
        let steps = match delta {
            mouse::ScrollDelta::Lines { y, .. } => y,
            mouse::ScrollDelta::Pixels { y, .. } => y / PIXELS_PER_STEP,
        };
        let pointer = (
            pointer.x / bounds.width.max(1.0) - 0.5,
            pointer.y / bounds.height.max(1.0) - 0.5,
        );
        let on_zoom = self.on_zoom.as_ref()?;
        Some(on_zoom(ZoomChange::Wheel { steps, pointer }))
    }

    fn can_drag(&self) -> bool {
        self.on_zoom.is_some() && self.screen.zoom().is_zoomed()
    }
}

#[doc(hidden)]
#[derive(Debug, Default)]
pub struct Held {
    modifiers: keyboard::Modifiers,
    /// Where the pointer was as it last dragged the picture.
    dragging: Option<Point>,
    fingers: usize,
}

impl<Message> shader::Program<Message> for Video<'_, Message> {
    type State = Held;
    type Primitive = draw::Primitive;

    fn update(
        &self,
        held: &mut Held,
        event: &Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<Action<Message>> {
        match event {
            Event::Window(window::Event::RedrawRequested(_)) => {
                self.player.next_redraw().map(Action::request_redraw_at)
            }
            Event::Mouse(mouse::Event::CursorMoved { position }) => {
                let moved = self.moved();
                self.dragged(held, *position, bounds).or(moved)
            }
            // Left to others too, as a double click may fill the screen.
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) if self.can_drag() => {
                held.dragging = cursor.position_over(bounds);
                None
            }
            Event::Mouse(
                mouse::Event::ButtonReleased(mouse::Button::Left) | mouse::Event::CursorLeft,
            ) => {
                held.dragging = None;
                None
            }
            Event::Mouse(mouse::Event::WheelScrolled { delta }) if held.modifiers.command() => {
                let pointer = cursor.position_in(bounds)?;
                let message = self.wheel(*delta, pointer, bounds)?;
                Some(Action::publish(message).and_capture())
            }
            Event::Touch(touch::Event::FingerPressed { position, .. }) => {
                held.fingers += 1;
                let drags = held.fingers == 1 && self.can_drag() && bounds.contains(*position);
                held.dragging = drags.then_some(*position);
                None
            }
            Event::Touch(touch::Event::FingerMoved { position, .. }) => {
                self.dragged(held, *position, bounds)
            }
            Event::Touch(touch::Event::FingerLifted { .. } | touch::Event::FingerLost { .. }) => {
                held.fingers = held.fingers.saturating_sub(1);
                held.dragging = None;
                None
            }
            Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) => {
                held.modifiers = *modifiers;
                None
            }
            _ => None,
        }
    }

    fn draw(&self, _: &Held, _: mouse::Cursor, bounds: Rectangle) -> draw::Primitive {
        let frame = self.player.picture();
        let extent = frame.as_ref().map_or((1.0, 1.0), |frame| {
            draw::fitted_extent(frame, self.transform, bounds.size())
        });
        draw::Primitive {
            id: self.screen.id,
            subtitle: self.player.subtitle_picture(),
            transform: self.transform,
            placed: self.screen.place(bounds.size(), extent),
            frame,
        }
    }

    fn mouse_interaction(
        &self,
        held: &Held,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        if held.dragging.is_some() {
            mouse::Interaction::Grabbing
        } else if !cursor.is_over(bounds) {
            mouse::Interaction::default()
        } else if self.hides_cursor {
            mouse::Interaction::Hidden
        } else if self.can_drag() {
            mouse::Interaction::Grab
        } else {
            mouse::Interaction::default()
        }
    }
}

impl<'a, Message: 'a> From<Video<'a, Message>> for Element<'a, Message> {
    fn from(video: Video<'a, Message>) -> Self {
        shader::Shader::new(video).width(Fill).height(Fill).into()
    }
}
