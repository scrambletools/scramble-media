//! Plays a file in a window: `cargo run --release -p scramble-media-view --example video -- <file>`.
//!
//! The wheel zooms with the command key held, dragging moves the zoomed picture, and R turns it.

use iced::{Element, Task, event, keyboard};
use scramble_media::{Options, Player, Source, Transform};
use scramble_media_view::{Screen, Video, ZoomChange};

struct App {
    player: Player,
    screen: Screen,
    transform: Transform,
}

#[derive(Debug, Clone)]
enum Message {
    Zoomed(ZoomChange),
    Turned,
}

fn update(app: &mut App, message: Message) -> Task<Message> {
    match message {
        Message::Zoomed(change) => {
            app.screen.change(change);
            println!("{:?}", app.screen.zoom());
        }
        Message::Turned => app.transform.turns = (app.transform.turns + 1) % 4,
    }
    Task::none()
}

fn view(app: &App) -> Element<'_, Message> {
    Video::new(&app.player, &app.screen)
        .transform(app.transform)
        .on_zoom(Message::Zoomed)
        .into()
}

fn turns(event: iced::Event, _: event::Status, _: iced::window::Id) -> Option<Message> {
    let iced::Event::Keyboard(keyboard::Event::KeyPressed { key, .. }) = event else {
        return None;
    };
    (key.as_ref() == keyboard::Key::Character("r")).then_some(Message::Turned)
}

fn main() -> iced::Result {
    let Some(file) = std::env::args().nth(1) else {
        eprintln!("which file?");
        std::process::exit(2);
    };
    scramble_media::init();
    let start = move || App {
        player: Player::open(Source::parse(&file), Options::default(), |event| {
            println!("{event:?}");
        }),
        screen: Screen::default(),
        transform: Transform::default(),
    };
    iced::application(start, update, view)
        .subscription(|_| event::listen_with(turns))
        .title("Video")
        .run()
}
