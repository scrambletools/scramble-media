//! Plays one round of each ring tone on an output device, for listening to
//! them, or rings one tone for a while as a call would.
//!
//! cargo run --release --example ring_tones -- [device id] [volume] [tone
//! seconds]

use scramble_media::ring::{Ringer, Tone};

fn main() {
    let mut args = std::env::args().skip(1);
    let device = args.next().filter(|id| !id.is_empty());
    let volume = args.next().and_then(|v| v.parse().ok()).unwrap_or(1.0);
    if let Some(tone) = args.next() {
        let tone = Tone::from_id(&tone).unwrap_or_default();
        let seconds = args.next().and_then(|s| s.parse().ok()).unwrap_or(10.0);
        let ringer = Ringer::start(device, volume, tone);
        std::thread::sleep(std::time::Duration::from_secs_f64(seconds));
        drop(ringer);
        return;
    }
    for tone in Tone::ALL {
        println!("{}", tone.id());
        let ringer = Ringer::once(device.clone(), volume, tone);
        std::thread::sleep(std::time::Duration::from_secs(3));
        drop(ringer);
    }
}
