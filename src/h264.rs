//! What an H.264 stream's sequence parameter set says of its profile and
//! level, to tell whether the stream meets the Basic Video Profile:
//! Constrained Baseline at level 4.0 or lower.

/// The profile and level an H.264 sequence parameter set gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sps {
    /// `profile_idc`: 66 Baseline, 77 Main, 100 High and so on.
    pub profile: u8,
    /// The `constraint_set` flags, `constraint_set0_flag` the top bit.
    pub constraints: u8,
    /// `level_idc`: ten times the level, 40 for 4.0.
    pub level: u8,
}

impl Sps {
    /// Whether the stream is Constrained Baseline (ITU-T H.264 §A.2.1.1):
    /// it keeps both the Baseline profile's constraints and the Main
    /// profile's, as its `profile_idc` or its `constraint_set0_flag` and
    /// `constraint_set1_flag` say.
    pub fn constrained_baseline(&self) -> bool {
        let baseline = self.profile == 66 || self.constraints & 0x80 != 0;
        let main = self.profile == 77 || self.constraints & 0x40 != 0;
        baseline && main
    }

    /// Whether the stream meets the Basic Video Profile: Constrained
    /// Baseline at level 4.0 or lower. Level 1b, `level_idc` 9 or 11, is
    /// lower too.
    pub fn basic_video(&self) -> bool {
        self.constrained_baseline() && self.level <= 40
    }

    /// Whether the stream meets the Basic Video Profile for pictures
    /// `width` by `height` at `rate` a second: as [`Self::basic_video`],
    /// and at no higher a level than [`level_for`] the pictures.
    pub fn basic_video_at(&self, width: u32, height: u32, rate: u32) -> bool {
        self.basic_video() && self.level <= level_for(width, height, rate)
    }
}

/// Each level's `level_idc`, with the most macroblocks a picture and a
/// second may hold at it and the most bits a second in the Baseline
/// profile, as ITU-T H.264 Table A-1 has them.
const LEVELS: [(u8, u32, u32, usize); 16] = [
    (10, 99, 1_485, 64_000),
    (11, 396, 3_000, 192_000),
    (12, 396, 6_000, 384_000),
    (13, 396, 11_880, 768_000),
    (20, 396, 11_880, 2_000_000),
    (21, 792, 19_800, 4_000_000),
    (22, 1_620, 20_250, 4_000_000),
    (30, 1_620, 40_500, 10_000_000),
    (31, 3_600, 108_000, 14_000_000),
    (32, 5_120, 216_000, 20_000_000),
    (40, 8_192, 245_760, 20_000_000),
    (41, 8_192, 245_760, 50_000_000),
    (42, 8_704, 522_240, 50_000_000),
    (50, 22_080, 589_824, 135_000_000),
    (51, 36_864, 983_040, 240_000_000),
    (52, 36_864, 2_073_600, 240_000_000),
];

/// The lowest `level_idc` that holds pictures `width` by `height` at
/// `rate` a second, which the Basic Video Profile has a talker keep to:
/// 31 at 720p and 40 at 1080p, up to 30 a second.
pub fn level_for(width: u32, height: u32, rate: u32) -> u8 {
    level_for_bits(width, height, rate, 0)
}

/// The lowest `level_idc` that holds pictures `width` by `height` at
/// `rate` a second, coded in `bits` a second.
pub fn level_for_bits(width: u32, height: u32, rate: u32, bits: usize) -> u8 {
    let blocks = width.div_ceil(16) * height.div_ceil(16);
    let each_second = blocks.saturating_mul(rate);
    LEVELS
        .iter()
        .find(|(_, most, most_a_second, most_bits)| {
            blocks <= *most && each_second <= *most_a_second && bits <= *most_bits
        })
        .map_or(52, |(level, ..)| *level)
}

/// The first sequence parameter set in `data`, H.264 in Annex B.
pub fn sps(data: &[u8]) -> Option<Sps> {
    let mut at = 0;
    while let Some(found) = data
        .get(at..)?
        .windows(3)
        .position(|window| window == [0, 0, 1])
    {
        let header = at + found + 3;
        if data.get(header).is_some_and(|nal| nal & 0x1f == 7) {
            let fields = unescaped(data.get(header + 1..)?, 3)?;
            return Some(Sps {
                profile: fields[0],
                constraints: fields[1],
                level: fields[2],
            });
        }
        at = header;
    }
    None
}

/// What comes before the first slice in `data`, H.264 in Annex B: a key
/// picture's parameter sets, as a decoder takes them first.
#[cfg_attr(not(any(target_os = "android", test)), allow(dead_code))]
pub fn before_slices(data: &[u8]) -> &[u8] {
    let slice = data
        .windows(4)
        .position(|unit| unit[..3] == [0, 0, 1] && matches!(unit[3] & 0x1f, 1..=5));
    &data[..slice.unwrap_or(0)]
}

/// The first `count` octets of a NAL unit's payload, without the
/// emulation prevention octets (the 3 after two zero octets) in it.
fn unescaped(payload: &[u8], count: usize) -> Option<Vec<u8>> {
    let mut octets = Vec::with_capacity(count);
    let mut zeros = 0;
    for &octet in payload {
        if octets.len() == count {
            break;
        }
        if zeros >= 2 && octet == 3 {
            zeros = 0;
            continue;
        }
        zeros = if octet == 0 { zeros + 1 } else { 0 };
        octets.push(octet);
    }
    (octets.len() == count).then_some(octets)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_sps_after_other_nal_units() {
        // An access unit delimiter, then the SPS of x264's Constrained
        // Baseline at level 4.0, then a PPS.
        let unit = [
            0, 0, 0, 1, 0x09, 0xf0, 0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x28, 0xda, 0, 0, 1, 0x68, 0xce,
        ];
        let sps = sps(&unit).expect("an SPS");
        assert_eq!(
            sps,
            Sps {
                profile: 66,
                constraints: 0xc0,
                level: 40
            }
        );
        assert!(sps.basic_video());
        assert_eq!(super::sps(&[0, 0, 1, 0x65, 0x88, 0x84]), None);
        assert_eq!(super::sps(&[0, 0, 1, 0x67, 0x42]), None);
    }

    #[test]
    fn the_sets_end_where_the_slices_start() {
        let unit = [
            0, 0, 1, 0x67, 0x42, 0, 0, 1, 0x68, 0xce, 0, 0, 1, 0x65, 0x88,
        ];
        assert_eq!(before_slices(&unit), &unit[..10]);
        assert!(before_slices(&[0, 0, 1, 0x41, 0x9a]).is_empty());
    }

    fn sps_of(profile: u8, constraints: u8, level: u8) -> Sps {
        Sps {
            profile,
            constraints,
            level,
        }
    }

    #[test]
    fn skips_emulation_prevention() {
        // profile_idc and the constraint flags zero, so an emulation
        // prevention octet comes before level_idc 1.
        let unit = [0, 0, 1, 0x67, 0, 0, 3, 1, 0x1f];
        assert_eq!(sps(&unit), Some(sps_of(0, 0, 1)));
        // A 3 after a single zero is the payload's own.
        let unit = [0, 0, 1, 0x67, 0x42, 0, 3, 0x1f];
        assert_eq!(sps(&unit), Some(sps_of(66, 0, 3)));
    }

    #[test]
    fn constrained_baseline_at_level_4_0_or_lower() {
        // Constrained Baseline, with constraint_set2_flag or without.
        assert!(sps_of(66, 0xc0, 40).basic_video());
        assert!(sps_of(66, 0xe0, 31).basic_video());
        // Main or High keeping the Baseline profile's constraints too.
        assert!(sps_of(77, 0x80, 31).basic_video());
        assert!(sps_of(100, 0xc0, 40).basic_video());
        // Baseline that may use what Main has not.
        assert!(!sps_of(66, 0x80, 31).basic_video());
        assert!(!sps_of(66, 0x00, 31).basic_video());
        // Main and High, as cameras send them: the Anker C200's Main 5.1.
        assert!(!sps_of(77, 0x00, 51).basic_video());
        assert!(!sps_of(77, 0x40, 40).basic_video());
        assert!(!sps_of(100, 0x00, 40).basic_video());
        // Above level 4.0.
        assert!(!sps_of(66, 0xc0, 41).basic_video());
        // Level 1b.
        assert!(sps_of(66, 0xd0, 11).basic_video());
    }

    #[test]
    fn levels_no_higher_than_the_pictures_need() {
        assert_eq!(level_for(1280, 720, 30), 31);
        assert_eq!(level_for(1920, 1080, 30), 40);
        assert_eq!(level_for(1920, 1080, 60), 42);
        assert_eq!(level_for(3840, 2160, 30), 51);
        assert_eq!(level_for(640, 480, 30), 30);
        assert_eq!(level_for(320, 240, 30), 13);
        // More bits a second than level 1.3 takes.
        assert_eq!(level_for_bits(320, 240, 30, 1_000_000), 20);
        assert_eq!(level_for_bits(1280, 720, 30, 4_000_000), 31);
        assert_eq!(level_for_bits(1920, 1080, 30, 25_000_000), 41);
        assert!(sps_of(66, 0xc0, 31).basic_video_at(1280, 720, 30));
        assert!(!sps_of(66, 0xc0, 40).basic_video_at(1280, 720, 30));
        assert!(sps_of(66, 0xc0, 40).basic_video_at(1920, 1080, 30));
        // Level 4.2, above the 4.0 a call keeps to.
        assert!(!sps_of(66, 0xc0, 42).basic_video_at(1920, 1080, 60));
    }
}
