//! Reads a video's size and profile from its SPS unit (H.264 7.3.2.1.1, H.265 7.3.2.2).

use crate::media::Codec;

#[derive(Clone, Debug, PartialEq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub profile: String,
    pub level: String,
    /// 1 for 4:2:0, 2 for 4:2:2, 3 for 4:4:4.
    pub chroma: u32,
    pub bit_depth: u32,
    pub chroma_bit_depth: u32,
}

/// `None` if the unit is damaged.
pub fn parse(codec: Codec, unit: &[u8]) -> Option<Picture> {
    let unit = unescape(unit);
    match codec {
        Codec::H264 => parse_h264(&unit),
        Codec::H265 => parse_h265(&unit),
        Codec::Other => None,
    }
}

/// Removes the bytes that keep a start code from appearing inside a unit.
pub fn unescape(unit: &[u8]) -> Vec<u8> {
    let mut data = Vec::with_capacity(unit.len());
    let mut zeros = 0;
    for &byte in unit {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        data.push(byte);
    }
    data
}

fn parse_h264(data: &[u8]) -> Option<Picture> {
    let &[_, profile, constraints, level, ref rest @ ..] = data else {
        return None;
    };
    let mut bits = Bits { data: rest, at: 0 };
    bits.golomb()?;
    let (mut chroma, mut depth, mut chroma_depth, mut is_separate) = (1, 8, 8, false);
    if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        chroma = bits.golomb()?;
        if chroma == 3 {
            is_separate = bits.flag()?;
        }
        depth = bits.golomb()?.checked_add(8)?;
        chroma_depth = bits.golomb()?.checked_add(8)?;
        bits.flag()?;
        if bits.flag()? {
            for list in 0..if chroma == 3 { 12 } else { 8 } {
                if bits.flag()? {
                    skip_scaling_list(&mut bits, if list < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    bits.golomb()?;
    match bits.golomb()? {
        0 => {
            bits.golomb()?;
        }
        1 => {
            bits.flag()?;
            bits.golomb()?;
            bits.golomb()?;
            for _ in 0..bits.golomb()?.min(256) {
                bits.golomb()?;
            }
        }
        _ => {}
    }
    bits.golomb()?;
    bits.flag()?;
    let width = bits.golomb()?.checked_add(1)?.checked_mul(16)?;
    let map_units = bits.golomb()?.checked_add(1)?;
    // Interlaced video counts pairs of rows.
    let fields = if bits.flag()? { 1 } else { 2 };
    let height = map_units.checked_mul(16 * fields)?;
    if fields == 2 {
        bits.flag()?;
    }
    bits.flag()?;
    let (x, y) = match if is_separate { 0 } else { chroma } {
        1 => (2, 2),
        2 => (2, 1),
        _ => (1, 1),
    };
    let (width, height) = bits.cropped(width, height, x, y * fields)?;
    let profile = match (profile, constraints) {
        (66, c) if c & 0x40 != 0 => "Constrained Baseline".into(),
        (66, _) => "Baseline".into(),
        (77, _) => "Main".into(),
        (88, _) => "Extended".into(),
        (100, _) => "High".into(),
        (110, _) => "High 10".into(),
        (122, _) => "High 4:2:2".into(),
        (244, _) => "High 4:4:4".into(),
        (other, _) => format!("profile {other}"),
    };
    Some(Picture {
        width,
        height,
        profile,
        level: format!("{}.{}", level / 10, level % 10),
        chroma,
        bit_depth: depth,
        chroma_bit_depth: chroma_depth,
    })
}

fn skip_scaling_list(bits: &mut Bits, size: u32) -> Option<()> {
    let (mut last, mut next) = (8i64, 8i64);
    for _ in 0..size {
        if next != 0 {
            let code = i64::from(bits.golomb()?);
            let delta = if code % 2 == 1 { (code + 1) / 2 } else { -(code / 2) };
            next = (last + delta).rem_euclid(256);
        }
        last = if next == 0 { last } else { next };
    }
    Some(())
}

fn parse_h265(data: &[u8]) -> Option<Picture> {
    let mut bits = Bits { data: data.get(2..)?, at: 0 };
    bits.read(4)?;
    let sub_layers = bits.read(3)?;
    bits.flag()?;
    // The profile and level: 12 bytes, then some for each sub-layer.
    let (profile, level) = (data.get(3)? & 0x1f, *data.get(14)?);
    bits.skip(96);
    let mut present = Vec::new();
    for _ in 0..sub_layers {
        present.push((bits.flag()?, bits.flag()?));
    }
    if sub_layers > 0 {
        bits.skip(2 * (8 - sub_layers as usize));
    }
    for (has_profile, has_level) in present {
        bits.skip(if has_profile { 88 } else { 0 } + if has_level { 8 } else { 0 });
    }
    bits.golomb()?;
    let chroma = bits.golomb()?;
    let is_separate = chroma == 3 && bits.flag()?;
    let (width, height) = (bits.golomb()?, bits.golomb()?);
    let (x, y) = match if is_separate { 0 } else { chroma } {
        1 => (2, 2),
        2 => (2, 1),
        _ => (1, 1),
    };
    let (width, height) = bits.cropped(width, height, x, y)?;
    Some(Picture {
        width,
        height,
        profile: match profile {
            1 => "Main".into(),
            2 => "Main 10".into(),
            3 => "Main Still Picture".into(),
            other => format!("profile {other}"),
        },
        level: format!("{}.{}", level / 30, level % 30 / 3),
        chroma,
        bit_depth: bits.golomb()?.checked_add(8)?,
        chroma_bit_depth: bits.golomb()?.checked_add(8)?,
    })
}

struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn flag(&mut self) -> Option<bool> {
        let byte = self.data.get(self.at / 8)?;
        let bit = byte >> (7 - self.at % 8) & 1;
        self.at += 1;
        Some(bit == 1)
    }

    fn read(&mut self, count: u32) -> Option<u32> {
        (0..count).try_fold(0, |n, _| Some(n << 1 | u32::from(self.flag()?)))
    }

    fn skip(&mut self, count: usize) {
        self.at += count;
    }

    /// A number of which the size is written as leading zeros.
    fn golomb(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
        }
        if zeros > 31 {
            return None;
        }
        Some((1u32 << zeros) - 1 + self.read(zeros)?)
    }

    /// Applies the cropping that may come next, in steps of `x` by `y`.
    fn cropped(&mut self, width: u32, height: u32, x: u32, y: u32) -> Option<(u32, u32)> {
        if !self.flag()? {
            return Some((width, height));
        }
        let mut sum = |step| {
            let sum = self.golomb()?.checked_add(self.golomb()?)?;
            sum.checked_mul(step)
        };
        let (across, down) = (sum(x)?, sum(y)?);
        Some((width.checked_sub(across)?, height.checked_sub(down)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::serve::mp4;
    use std::path::Path;

    /// The SPS of a test clip.
    fn sps(clip: &str) -> (Codec, Vec<u8>) {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
        let video = mp4::open(&path.join(clip)).unwrap();
        let codec = video.codec;
        let mut units = video.parameters.into_iter();
        let sps = units.find(|unit| codec.kind(unit) == codec.sps_kind());
        (codec, sps.unwrap())
    }

    #[test]
    fn test_clips() {
        // 120 rows are not whole blocks, so both are cropped.
        for (clip, profile) in [("h264.mp4", "High"), ("h265.mp4", "Main")] {
            let (codec, sps) = sps(clip);
            let picture = parse(codec, &sps).unwrap();
            assert_eq!((picture.width, picture.height), (160, 120), "{clip}");
            assert_eq!(picture.profile, profile);
            assert_eq!((picture.chroma, picture.bit_depth), (1, 8));
        }
    }

    #[test]
    fn damage_does_not_panic() {
        for clip in ["h264.mp4", "h265.mp4"] {
            let (codec, sps) = sps(clip);
            for size in 0..sps.len() {
                parse(codec, &sps[..size]);
                for value in [0, 0xff, 0x55] {
                    let mut damaged = sps.clone();
                    damaged[size] = value;
                    parse(codec, &damaged);
                }
            }
        }
    }
}
