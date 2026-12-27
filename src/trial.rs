//! A picture decoder on a graphics card that may not decode the stream
//! after all, with one on the processor to take over: for a stream that
//! cannot be read twice, as one from a network.

use std::collections::VecDeque;

use ffmpeg_next as ffmpeg;

use crate::ffi::PictureKind;

/// How many packets the card may take from a key picture on without
/// giving a picture.
const PATIENCE: usize = 16;

/// Says whether the card decoded a stream of this kind.
type Verdict = fn(PictureKind, bool);

/// A picture decoder, FFmpeg's, which may be on trial: until a decoder on
/// a graphics card gives its first picture, the packets it takes are
/// kept, and where it fails a decoder on the processor starts over from
/// them, so no picture is lost and nothing is read again.
pub(crate) struct TriedDecoder {
    decoder: ffmpeg::decoder::Video,
    trial: Option<Trial>,
    /// Packets kept from the trial that the processor has yet to take.
    replay: VecDeque<ffmpeg::Packet>,
    /// The stream ended, which the decoder hears once `replay` is empty.
    ending: bool,
    /// What the card failed at, until the processor decodes it: a broken
    /// stream says nothing of the card.
    doubted: Option<(PictureKind, Verdict)>,
    fell_back: bool,
}

struct Trial {
    spare: ffmpeg::decoder::Video,
    kind: PictureKind,
    verdict: Verdict,
    /// Every packet since the first key picture. Before one, no decoder
    /// can start, so a failure there is not the card's.
    kept: VecDeque<ffmpeg::Packet>,
    ended: bool,
}

impl TriedDecoder {
    /// `decoder` as it is, not on trial.
    pub fn trusted(decoder: ffmpeg::decoder::Video) -> Self {
        Self {
            decoder,
            trial: None,
            replay: VecDeque::new(),
            ending: false,
            doubted: None,
            fell_back: false,
        }
    }

    /// `decoder` on trial, with `spare` to take over. `verdict` hears how
    /// it went for `kind`, once that is known.
    pub fn on_trial(
        decoder: ffmpeg::decoder::Video,
        spare: ffmpeg::decoder::Video,
        kind: PictureKind,
        verdict: Verdict,
    ) -> Self {
        Self {
            trial: Some(Trial {
                spare,
                kind,
                verdict,
                kept: VecDeque::new(),
                ended: false,
            }),
            ..Self::trusted(decoder)
        }
    }

    pub fn width(&self) -> u32 {
        self.decoder.width()
    }

    pub fn height(&self) -> u32 {
        self.decoder.height()
    }

    /// Whether the processor took over since this was last asked.
    pub fn take_fell_back(&mut self) -> bool {
        std::mem::take(&mut self.fell_back)
    }

    pub fn send_packet(&mut self, packet: &ffmpeg::Packet) -> Result<(), ffmpeg::Error> {
        if !self.replay.is_empty() {
            self.replay.push_back(packet.clone());
            return Ok(());
        }
        let sent = self.decoder.send_packet(packet);
        if sent.is_err_and(is_again) {
            return sent;
        }
        if let Some(trial) = &mut self.trial
            && (packet.is_key() || !trial.kept.is_empty())
        {
            trial.kept.push_back(packet.clone());
            if sent.is_err() {
                self.fall_back();
                return Ok(());
            }
        }
        sent
    }

    pub fn send_eof(&mut self) -> Result<(), ffmpeg::Error> {
        if !self.replay.is_empty() {
            self.ending = true;
            return Ok(());
        }
        if let Some(trial) = &mut self.trial {
            trial.ended = true;
        }
        self.decoder.send_eof()
    }

    pub fn receive_frame(&mut self, frame: &mut ffmpeg::frame::Video) -> Result<(), ffmpeg::Error> {
        loop {
            while let Some(packet) = self.replay.front() {
                match self.decoder.send_packet(packet) {
                    Err(error) if is_again(error) => break,
                    Err(_) => self.doubted = None,
                    Ok(()) => {}
                }
                self.replay.pop_front();
            }
            if self.ending && self.replay.is_empty() {
                self.ending = false;
                let _ = self.decoder.send_eof();
            }
            let error = match self.decoder.receive_frame(frame) {
                Ok(()) => {
                    if let Some(trial) = self.trial.take() {
                        (trial.verdict)(trial.kind, true);
                    }
                    if let Some((kind, verdict)) = self.doubted.take() {
                        verdict(kind, false);
                    }
                    return Ok(());
                }
                Err(error) => error,
            };
            if !is_again(error) {
                self.doubted = None;
            }
            let kept = self.trial.as_ref().map_or(0, |trial| trial.kept.len());
            if kept > 0 && (!is_again(error) || kept >= PATIENCE) {
                self.fall_back();
            } else if self.replay.is_empty() || !is_again(error) {
                return Err(error);
            }
        }
    }

    /// Forgets what it holds, for packets from elsewhere in the stream.
    pub fn flush(&mut self) {
        self.decoder.flush();
        self.replay.clear();
        self.ending = false;
        self.doubted = None;
        if let Some(trial) = &mut self.trial {
            trial.kept.clear();
            trial.ended = false;
        }
    }

    /// Ends the trial with the processor's decoder in the card's place,
    /// to start over from the packets kept.
    fn fall_back(&mut self) {
        if let Some(trial) = self.trial.take() {
            self.decoder = trial.spare;
            self.replay = trial.kept;
            self.ending = trial.ended;
            self.doubted = Some((trial.kind, trial.verdict));
            self.fell_back = true;
        }
    }
}

/// Whether a decoder only wants its pictures taken, or more packets.
fn is_again(error: ffmpeg::Error) -> bool {
    matches!(error, ffmpeg::Error::Other { errno } if errno == ffmpeg::util::error::EAGAIN)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// Where the test's key pictures are, of its 24.
    const KEYS: [usize; 2] = [0, 12];
    const PICTURES: usize = 24;

    /// What each test's decoder said of its card, by the test's kind.
    static SAID: Mutex<Vec<(PictureKind, bool)>> = Mutex::new(Vec::new());

    fn say(kind: PictureKind, decodes: bool) {
        SAID.lock().unwrap().push((kind, decodes));
    }

    fn said(kind: PictureKind) -> Vec<bool> {
        let said = SAID.lock().unwrap();
        said.iter()
            .filter(|(of, _)| *of == kind)
            .map(|(_, decodes)| *decodes)
            .collect()
    }

    /// 24 AV1 pictures of 64x64 from libaom, a key picture every 12.
    fn stream() -> (ffmpeg::codec::Parameters, Vec<ffmpeg::Packet>) {
        crate::init();
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/av1.ivf");
        let mut input = ffmpeg::format::input(path).unwrap();
        let parameters = input.stream(0).unwrap().parameters();
        let packets: Vec<_> = input.packets().map(|(_, packet)| packet).collect();
        let keys: Vec<_> = (0..packets.len())
            .filter(|at| packets[*at].is_key())
            .collect();
        assert_eq!((packets.len(), &keys[..]), (PICTURES, &KEYS[..]));
        (parameters, packets)
    }

    fn open(
        parameters: &ffmpeg::codec::Parameters,
        codec: ffmpeg::Codec,
    ) -> ffmpeg::decoder::Video {
        let mut context = ffmpeg::codec::Context::new_with_codec(codec);
        context.set_parameters(parameters.clone()).unwrap();
        context.decoder().video().unwrap()
    }

    /// FFmpeg's own AV1 decoder with no card, which fails at a picture
    /// just as it does on a card without an AV1 decoder.
    fn no_card(parameters: &ffmpeg::codec::Parameters) -> ffmpeg::decoder::Video {
        let codec = ffmpeg::codec::decoder::find_by_name("av1").expect("FFmpeg's AV1 decoder");
        open(parameters, codec)
    }

    /// The decoder on the processor, dav1d.
    fn processor(parameters: &ffmpeg::codec::Parameters) -> ffmpeg::decoder::Video {
        open(
            parameters,
            ffmpeg::decoder::find(ffmpeg::codec::Id::AV1).expect("an AV1 decoder"),
        )
    }

    /// A picture's time and brightness.
    type Shown = (Option<i64>, Vec<u8>);

    fn drain(decoder: &mut TriedDecoder, shown: &mut Vec<Shown>) {
        let mut frame = ffmpeg::frame::Video::empty();
        while decoder.receive_frame(&mut frame).is_ok() {
            // The picture alone, not the padding at its rows' ends.
            let width = frame.width() as usize;
            let rows = frame.data(0).chunks(frame.stride(0));
            let luma = rows.flat_map(|row| &row[..width]).copied().collect();
            shown.push((frame.pts(), luma));
        }
    }

    /// Every picture of `packets`, taken as playing and exporting do.
    fn play(decoder: &mut TriedDecoder, packets: &[ffmpeg::Packet]) -> Vec<Shown> {
        let mut shown = Vec::new();
        for packet in packets {
            if decoder.send_packet(packet).is_ok() {
                drain(decoder, &mut shown);
            }
        }
        let _ = decoder.send_eof();
        drain(decoder, &mut shown);
        shown
    }

    /// What the processor alone makes of `packets`.
    fn expected(parameters: &ffmpeg::codec::Parameters, packets: &[ffmpeg::Packet]) -> Vec<Shown> {
        play(&mut TriedDecoder::trusted(processor(parameters)), packets)
    }

    #[test]
    fn a_card_without_av1_loses_no_picture() {
        let (parameters, packets) = stream();
        let wanted = expected(&parameters, &packets);
        assert_eq!(wanted.len(), PICTURES);
        // As it was: with nothing to take over, every picture is lost.
        let mut alone = TriedDecoder::trusted(no_card(&parameters));
        assert_eq!(play(&mut alone, &packets).len(), 0);

        let kind = (1, 0, 64, 64);
        let (card, spare) = (no_card(&parameters), processor(&parameters));
        let mut decoder = TriedDecoder::on_trial(card, spare, kind, say);
        assert!(play(&mut decoder, &packets) == wanted);
        assert_eq!(said(kind), [false]);
        assert!(decoder.take_fell_back());
        assert!(!decoder.take_fell_back(), "said once");
    }

    #[test]
    fn a_card_that_decodes_keeps_the_stream() {
        let (parameters, packets) = stream();
        let kind = (2, 0, 64, 64);
        // The one to take over would lose every picture.
        let (card, spare) = (processor(&parameters), no_card(&parameters));
        let mut decoder = TriedDecoder::on_trial(card, spare, kind, say);
        assert!(play(&mut decoder, &packets) == expected(&parameters, &packets));
        assert_eq!(said(kind), [true]);
        assert!(!decoder.take_fell_back());
        assert!(decoder.trial.is_none(), "no more packets are kept");
    }

    #[test]
    fn a_stream_joined_between_keys_is_judged_at_the_next() {
        let (parameters, packets) = stream();
        let kind = (3, 0, 64, 64);
        let (card, spare) = (no_card(&parameters), processor(&parameters));
        let mut decoder = TriedDecoder::on_trial(card, spare, kind, say);
        for packet in &packets[3..KEYS[1]] {
            let _ = decoder.send_packet(packet);
            drain(&mut decoder, &mut Vec::new());
        }
        assert!(decoder.trial.is_some(), "still on trial before a key");
        let rest = &packets[KEYS[1]..];
        assert!(play(&mut decoder, rest) == expected(&parameters, rest));
        assert_eq!(said(kind), [false]);
    }

    #[test]
    fn a_broken_picture_is_not_held_against_the_card() {
        let (parameters, packets) = stream();
        let kind = (4, 0, 64, 64);
        let (card, spare) = (no_card(&parameters), processor(&parameters));
        let mut decoder = TriedDecoder::on_trial(card, spare, kind, say);
        let mut broken = packets.clone();
        broken[0].data_mut().unwrap()[2..].fill(0xff);
        let shown = play(&mut decoder, &broken);
        // From the next key on, all show.
        assert!(shown.ends_with(&expected(&parameters, &packets[KEYS[1]..])));
        assert_eq!(said(kind), [false; 0]);
    }

    #[test]
    fn a_seek_forgets_the_packets_kept() {
        let (parameters, packets) = stream();
        let kind = (5, 0, 64, 64);
        let (card, spare) = (no_card(&parameters), processor(&parameters));
        let mut decoder = TriedDecoder::on_trial(card, spare, kind, say);
        decoder.send_packet(&packets[0]).unwrap();
        assert!(!decoder.replay.is_empty());
        decoder.flush();
        let rest = &packets[KEYS[1]..];
        assert!(play(&mut decoder, rest) == expected(&parameters, rest));
    }

    #[test]
    fn a_stream_of_one_picture_shows_it() {
        let (parameters, packets) = stream();
        let kind = (6, 0, 64, 64);
        let (card, spare) = (no_card(&parameters), processor(&parameters));
        let mut decoder = TriedDecoder::on_trial(card, spare, kind, say);
        assert_eq!(play(&mut decoder, &packets[..1]).len(), 1);
    }
}
