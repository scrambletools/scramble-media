//! A call's sound as Opus: mono at 48 kHz in 20 ms frames, coded and
//! decoded through FFmpeg's libopus, and resampled to and from a
//! device's rate.

use std::time::Duration;

use ffmpeg_next as ffmpeg;

use crate::ffi;

/// The rate a call's sound is sampled at, and the samples in each 20 ms
/// frame of it.
pub const SOUND_RATE: u32 = 48_000;
pub const SOUND_FRAME: usize = 960;

/// How much sound the sound server takes from a call's speaker, or hands
/// over from its microphone, at a time on Linux: little, as each side
/// hears the other that much later.
pub(crate) const CALL_PERIOD: Duration = Duration::from_millis(10);

/// A frame of a call's sound coded as Opus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodedSound {
    /// When its first sample was taken.
    pub time: Duration,
    pub data: Vec<u8>,
}

/// Codes a call's sound, mono at 48 kHz, as Opus in 20 ms frames, through
/// FFmpeg's libopus, set for speech.
pub struct SoundCoder {
    encoder: ffmpeg::encoder::Audio,
    frame: ffmpeg::frame::Audio,
    /// Samples in the frame so far, and when its first was taken.
    filled: usize,
    start: Duration,
    packet: ffmpeg::Packet,
    count: i64,
}

impl SoundCoder {
    /// A coder at about `bits` a second.
    pub fn new(bits: u32) -> Result<Self, String> {
        crate::init();
        let codec = ffmpeg::encoder::find_by_name("libopus").ok_or("this FFmpeg has no libopus")?;
        let mut encoder = ffmpeg::codec::Context::new_with_codec(codec)
            .encoder()
            .audio()
            .map_err(|error| error.to_string())?;
        encoder.set_rate(SOUND_RATE as i32);
        encoder.set_format(ffmpeg::format::Sample::F32(
            ffmpeg::format::sample::Type::Packed,
        ));
        encoder.set_channel_layout(ffmpeg::ChannelLayout::default(1));
        encoder.set_time_base(ffmpeg::Rational::new(1, SOUND_RATE as i32));
        encoder.set_bit_rate(bits as usize);
        let mut options = ffmpeg::Dictionary::new();
        options.set("application", "voip");
        options.set("frame_duration", "20");
        options.set("vbr", "on");
        let encoder = encoder
            .open_as_with(codec, options)
            .map_err(|error| error.to_string())?;
        let frame = ffmpeg::frame::Audio::new(
            ffmpeg::format::Sample::F32(ffmpeg::format::sample::Type::Packed),
            SOUND_FRAME,
            ffmpeg::ChannelLayout::default(1),
        );
        Ok(Self {
            encoder,
            frame,
            filled: 0,
            start: Duration::ZERO,
            packet: ffmpeg::Packet::empty(),
            count: 0,
        })
    }

    /// Codes `samples`, the first taken at `time`, giving each frame
    /// they fill.
    pub fn code(&mut self, samples: &[f32], time: Duration) -> Result<Vec<CodedSound>, String> {
        let mut coded = Vec::new();
        let mut at = 0;
        while at < samples.len() {
            if self.filled == 0 {
                self.start = time + sample_time(at);
            }
            let take = (SOUND_FRAME - self.filled).min(samples.len() - at);
            self.frame.plane_mut::<f32>(0)[self.filled..self.filled + take]
                .copy_from_slice(&samples[at..at + take]);
            self.filled += take;
            at += take;
            if self.filled == SOUND_FRAME {
                self.filled = 0;
                self.frame.set_pts(Some(self.count));
                self.count += SOUND_FRAME as i64;
                self.encoder
                    .send_frame(&self.frame)
                    .map_err(|error| error.to_string())?;
                while self.encoder.receive_packet(&mut self.packet).is_ok() {
                    if let Some(data) = self.packet.data() {
                        coded.push(CodedSound {
                            time: self.start,
                            data: data.to_vec(),
                        });
                    }
                }
            }
        }
        Ok(coded)
    }
}

/// How long after a frame's first sample its `at`th sample is.
pub(crate) fn sample_time(at: usize) -> Duration {
    Duration::from_nanos(at as u64 * 1_000_000_000 / u64::from(SOUND_RATE))
}

/// Decodes a call's Opus sound to mono samples at 48 kHz.
pub struct SoundDecoder {
    decoder: ffmpeg::decoder::Audio,
    frame: ffmpeg::frame::Audio,
}

impl SoundDecoder {
    pub fn new() -> Result<Self, String> {
        crate::init();
        let codec = ffmpeg::decoder::find_by_name("libopus")
            .or_else(|| ffmpeg::decoder::find(ffmpeg::codec::Id::OPUS))
            .ok_or("this FFmpeg decodes no Opus")?;
        let mut context = ffmpeg::codec::Context::new_with_codec(codec);
        ffi::set_sound(&mut context, SOUND_RATE, 1);
        let decoder = context
            .decoder()
            .audio()
            .map_err(|error| error.to_string())?;
        Ok(Self {
            decoder,
            frame: ffmpeg::frame::Audio::empty(),
        })
    }

    /// The samples in one coded frame.
    pub fn decode(&mut self, data: &[u8]) -> Result<Vec<f32>, String> {
        self.decoder
            .send_packet(&ffmpeg::Packet::copy(data))
            .map_err(|error| error.to_string())?;
        let mut samples = Vec::with_capacity(SOUND_FRAME);
        while self.decoder.receive_frame(&mut self.frame).is_ok() {
            match self.frame.format() {
                ffmpeg::format::Sample::F32(_) => {
                    samples.extend_from_slice(&self.frame.plane::<f32>(0)[..self.frame.samples()]);
                }
                ffmpeg::format::Sample::I16(_) => samples.extend(
                    self.frame.plane::<i16>(0)[..self.frame.samples()]
                        .iter()
                        .map(|sample| f32::from(*sample) / 32_768.0),
                ),
                other => return Err(format!("Opus decoded to {other:?}")),
            }
        }
        Ok(samples)
    }
}

/// Resamples one channel of sound from one rate to another, through
/// FFmpeg's resampler; it hands back what it has, keeping a few samples
/// for the filter.
pub(crate) struct Resampler {
    context: Option<ffmpeg::software::resampling::Context>,
    rates: (u32, u32),
}

impl Resampler {
    pub(crate) fn new(from: u32, to: u32) -> Result<Self, String> {
        crate::init();
        let mono = ffmpeg::format::Sample::F32(ffmpeg::format::sample::Type::Packed);
        let context = (from != to)
            .then(|| {
                ffmpeg::software::resampling::Context::get(
                    mono,
                    ffmpeg::ChannelLayout::MONO,
                    from,
                    mono,
                    ffmpeg::ChannelLayout::MONO,
                    to,
                )
            })
            .transpose()
            .map_err(|error| error.to_string())?;
        Ok(Self {
            context,
            rates: (from, to),
        })
    }

    pub(crate) fn run(&mut self, samples: &[f32]) -> Result<Vec<f32>, String> {
        let Some(context) = self.context.as_mut() else {
            return Ok(samples.to_vec());
        };
        if samples.is_empty() {
            return Ok(Vec::new());
        }
        let mono = ffmpeg::format::Sample::F32(ffmpeg::format::sample::Type::Packed);
        let mut input = ffmpeg::frame::Audio::new(mono, samples.len(), ffmpeg::ChannelLayout::MONO);
        input.set_rate(self.rates.0);
        input.plane_mut::<f32>(0)[..samples.len()].copy_from_slice(samples);
        let room = samples.len() * self.rates.1 as usize / self.rates.0.max(1) as usize + 64;
        let mut output = ffmpeg::frame::Audio::new(mono, room, ffmpeg::ChannelLayout::MONO);
        context
            .run(&input, &mut output)
            .map_err(|error| error.to_string())?;
        Ok(output.plane::<f32>(0)[..output.samples()].to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A second of a 440 Hz tone goes through Opus and comes back as 50
    /// frames that still hold it, each stamped 20 ms after the last.
    #[test]
    fn a_tone_goes_through_opus() {
        let mut coder = SoundCoder::new(32_000).unwrap();
        let mut decoder = SoundDecoder::new().unwrap();
        let tone: Vec<f32> = (0..SOUND_RATE as usize)
            .map(|at| (at as f32 * 440.0 * std::f32::consts::TAU / SOUND_RATE as f32).sin() * 0.5)
            .collect();
        let mut coded = Vec::new();
        for (index, chunk) in tone.chunks(441).enumerate() {
            coded.extend(coder.code(chunk, sample_time(index * 441)).unwrap());
        }
        assert_eq!(coded.len(), 50);
        for (index, frame) in coded.iter().enumerate() {
            assert_eq!(frame.time, Duration::from_millis(index as u64 * 20));
            assert!(frame.data.len() < 200, "{} bytes", frame.data.len());
        }
        let mut decoded = Vec::new();
        for frame in &coded {
            decoded.extend(decoder.decode(&frame.data).unwrap());
        }
        assert!(
            decoded.len() >= 48 * SOUND_FRAME,
            "{} samples",
            decoded.len()
        );
        // The tone's power comes back, and it lines up with a 440 Hz sine.
        let later = &decoded[SOUND_FRAME * 10..SOUND_FRAME * 40];
        let power = later.iter().map(|sample| sample * sample).sum::<f32>() / later.len() as f32;
        assert!((0.08..0.17).contains(&power), "power {power}");
        let correlation = |hz: f32| {
            let (mut sine, mut cosine) = (0.0f32, 0.0f32);
            for (at, sample) in later.iter().enumerate() {
                let phase = at as f32 * hz * std::f32::consts::TAU / SOUND_RATE as f32;
                sine += sample * phase.sin();
                cosine += sample * phase.cos();
            }
            (sine * sine + cosine * cosine).sqrt() / later.len() as f32
        };
        assert!(correlation(440.0) > 0.2, "{}", correlation(440.0));
        assert!(correlation(1000.0) < 0.02, "{}", correlation(1000.0));
    }

    /// Half a second of a 1 kHz tone resampled to 44.1 kHz and back keeps
    /// its length, to within the filter's few samples, and its tone.
    #[test]
    fn resampling_keeps_length_and_tone() {
        let tone: Vec<f32> = (0..24_000)
            .map(|at| (at as f32 * 1000.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.5)
            .collect();
        let mut down = Resampler::new(48_000, 44_100).unwrap();
        let mut up = Resampler::new(44_100, 48_000).unwrap();
        let mut lower = Vec::new();
        for chunk in tone.chunks(960) {
            lower.extend(down.run(chunk).unwrap());
        }
        assert!((22_000..=22_050).contains(&lower.len()), "{}", lower.len());
        let mut back = Vec::new();
        for chunk in lower.chunks(882) {
            back.extend(up.run(chunk).unwrap());
        }
        assert!((23_900..=24_000).contains(&back.len()), "{}", back.len());
        let middle = &back[4_000..20_000];
        let power = middle.iter().map(|sample| sample * sample).sum::<f32>() / middle.len() as f32;
        assert!((0.11..0.14).contains(&power), "power {power}");
        assert_eq!(
            Resampler::new(48_000, 48_000)
                .unwrap()
                .run(&tone[..10])
                .unwrap(),
            tone[..10]
        );
    }
}
