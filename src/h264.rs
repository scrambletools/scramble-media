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
}
