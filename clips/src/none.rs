use std::sync::mpsc::Sender;

use crate::{Error, Frames, Result};

pub fn camera_size(_front: bool) -> Option<(u32, u32)> {
    None
}

pub fn run_camera(_front: bool, _side: u32, _frames: &Frames, started: &Sender<Result<()>>) {
    let _ = started.send(Err(Error::Unavailable));
}
