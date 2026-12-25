//! Splits video frames into RTP packets (RFC 6184 for H.264, RFC 7798 for H.265), and describes
//! the stream to players (SDP).

use super::mp4::{Framing, Video};
use crate::auth::{base64, random};
use crate::media::Codec;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The RTP clock rate that both video formats must use.
const CLOCK: i128 = 90_000;
/// Most bytes after the RTP header, so that a packet also fits in a network packet.
const MAX_PAYLOAD: usize = 1400;
const PAYLOAD_TYPE: u8 = 96;

/// RTP clock ticks for a time in the video.
pub fn ticks(time: i128, timescale: u32) -> u32 {
    // Wrapping is how RTP timestamps work.
    (time * CLOCK).div_euclid(timescale.into()) as u32
}

/// Writes packets framed for sending over the RTSP connection ("interleaved").
pub struct Packetizer {
    codec: Codec,
    channels: (u8, u8),
    ssrc: u32,
    pub sequence: u16,
    packets: u32,
    bytes: u32,
}

impl Packetizer {
    pub fn new(codec: Codec, channels: (u8, u8), ssrc: u32, sequence: u16) -> Self {
        Self { codec, channels, ssrc, sequence, packets: 0, bytes: 0 }
    }

    /// Adds a frame, given as NAL units, to `out`.
    pub fn frame(&mut self, out: &mut Vec<u8>, units: &[&[u8]], timestamp: u32) {
        for (i, unit) in units.iter().enumerate() {
            let is_last = i + 1 == units.len();
            if unit.len() <= MAX_PAYLOAD {
                self.packet(out, &[unit], timestamp, is_last);
                continue;
            }
            // Too big for one packet. Each part says what the whole unit is, and whether it is
            // the first or the last part.
            let (header, kind, size) = match self.codec {
                Codec::H264 => ([unit[0] & 0xe0 | 28, 0], unit[0] & 0x1f, 1),
                _ => ([unit[0] & 0x81 | 49 << 1, unit[1]], unit[0] >> 1 & 0x3f, 2),
            };
            let mut parts = unit[size..].chunks(MAX_PAYLOAD - size - 1).peekable();
            let mut start = 0x80;
            while let Some(part) = parts.next() {
                let end = if parts.peek().is_none() { 0x40 } else { 0 };
                let payload = [&header[..size], &[start | end | kind], part];
                self.packet(out, &payload, timestamp, is_last && end != 0);
                start = 0;
            }
        }
    }

    fn packet(&mut self, out: &mut Vec<u8>, payload: &[&[u8]], timestamp: u32, marker: bool) {
        let size: usize = payload.iter().map(|part| part.len()).sum();
        out.extend([b'$', self.channels.0]);
        out.extend((12 + size as u16).to_be_bytes());
        out.extend([0x80, u8::from(marker) << 7 | PAYLOAD_TYPE]);
        out.extend(self.sequence.to_be_bytes());
        out.extend(timestamp.to_be_bytes());
        out.extend(self.ssrc.to_be_bytes());
        for part in payload {
            out.extend(*part);
        }
        self.sequence = self.sequence.wrapping_add(1);
        self.packets = self.packets.wrapping_add(1);
        self.bytes = self.bytes.wrapping_add(size as u32);
    }

    /// Adds a sender report (RTCP): which RTP timestamp is now.
    pub fn report(&mut self, out: &mut Vec<u8>, timestamp: u32) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
        // Seconds since 1900, and 32 bits of fraction.
        let seconds = (now.as_secs() + 2_208_988_800) as u32;
        let fraction = ((u64::from(now.subsec_nanos()) << 32) / 1_000_000_000) as u32;
        let report = [seconds, fraction, timestamp, self.packets, self.bytes];
        // Every report must also carry a name for the sender.
        let name = b"\x01\x06camkit\0\0\0\0";
        out.extend([b'$', self.channels.1]);
        out.extend((28 + 8 + name.len() as u16).to_be_bytes());
        out.extend([0x80, 200, 0, 6]);
        out.extend(self.ssrc.to_be_bytes());
        out.extend(report.iter().flat_map(|n| n.to_be_bytes()));
        out.extend([0x81, 202, 0, 1 + name.len() as u8 / 4]);
        out.extend(self.ssrc.to_be_bytes());
        out.extend(name);
    }

    /// Adds the message that the stream is over (RTCP BYE).
    pub fn goodbye(&mut self, out: &mut Vec<u8>, timestamp: u32) {
        self.report(out, timestamp);
        out.extend([b'$', self.channels.1, 0, 8, 0x81, 203, 0, 1]);
        out.extend(self.ssrc.to_be_bytes());
    }
}

/// The packets without `percent` percent of those on the `video` channel, chosen at random. Their
/// sequence numbers are used up, so a player sees the loss. Reports are never lost.
pub fn lose(mut packets: &[u8], video: u8, percent: f64) -> Vec<u8> {
    let mut kept = Vec::with_capacity(packets.len());
    while let [_, channel, high, low, ..] = packets {
        let size = 4 + usize::from(u16::from_be_bytes([*high, *low]));
        let (packet, rest) = packets.split_at(size.min(packets.len()));
        let is_lost = *channel == video && ((random() % 1_000_000) as f64) < percent * 10_000.0;
        if !is_lost {
            kept.extend_from_slice(packet);
        }
        packets = rest;
    }
    kept
}

/// Splits a stored frame into NAL units, and puts the decoder's parameters into keyframes that
/// lack them, so that a player can start at any keyframe.
pub fn units<'a>(video: &'a Video, data: &'a [u8], is_keyframe: bool) -> Vec<&'a [u8]> {
    let mut units = match video.framing {
        Framing::Avcc(length_size) => avcc_units(data, length_size, video.codec),
        Framing::AnnexB => annexb_units(data),
    };
    let delimiter = match video.codec {
        Codec::H264 => 9,
        _ => 35,
    };
    let kind = |unit: &[u8]| video.codec.kind(unit);
    let sps = video.codec.sps_kind();
    if is_keyframe && !units.iter().any(|unit| kind(unit) == sps) {
        // A delimiter must stay in front.
        let at = units.first().is_some_and(|unit| kind(unit) == delimiter);
        let at = usize::from(at);
        units.splice(at..at, video.parameters.iter().map(Vec::as_slice));
    }
    units
}

/// Describes the video. `end` is its length in seconds, if it ends.
pub fn sdp(video: &Video, end: Option<f64>) -> String {
    let of_kind = |kind: u8| {
        let units = video.parameters.iter();
        let units = units.filter(|unit| video.codec.kind(unit) == kind);
        units.map(|unit| base64(unit)).collect::<Vec<_>>().join(",")
    };
    let mut format = Vec::new();
    let name = match video.codec {
        Codec::H264 => {
            format.push("packetization-mode=1".to_string());
            if let Some(sps) = video.parameters.iter().find(|unit| unit[0] & 0x1f == 7) {
                format.push(format!("profile-level-id={:02X}{:02X}{:02X}", sps[1], sps[2], sps[3]));
                format.push(format!("sprop-parameter-sets={},{}", of_kind(7), of_kind(8)));
            }
            "H264"
        }
        _ => {
            for (name, kind) in [("vps", 32), ("sps", 33), ("pps", 34)] {
                let units = of_kind(kind);
                if !units.is_empty() {
                    format.push(format!("sprop-{name}={units}"));
                }
            }
            "H265"
        }
    };
    let mut lines = vec![
        "v=0".to_string(),
        "o=- 0 0 IN IP4 0.0.0.0".into(),
        "s=camkit".into(),
        "c=IN IP4 0.0.0.0".into(),
        "t=0 0".into(),
        "a=control:*".into(),
        format!("a=range:{}", range(end)),
        format!("m=video 0 RTP/AVP {PAYLOAD_TYPE}"),
        format!("a=rtpmap:{PAYLOAD_TYPE} {name}/{CLOCK}"),
    ];
    if !format.is_empty() {
        lines.push(format!("a=fmtp:{PAYLOAD_TYPE} {}", format.join(";")));
    }
    lines.push("a=control:trackID=1".into());
    lines.iter().map(|line| format!("{line}\r\n")).collect()
}

/// Splits a frame whose NAL units each follow a big-endian length of `length_size` bytes.
fn avcc_units(data: &[u8], length_size: usize, codec: Codec) -> Vec<&[u8]> {
    let mut units = Vec::new();
    let mut rest = data;
    while let Some((length, after)) = rest.split_at_checked(length_size) {
        let length = length.iter().fold(0, |n, b| n << 8 | usize::from(*b));
        let (unit, after) = after.split_at(length.min(after.len()));
        // Shorter than its own header is damage, or padding.
        if unit.len() > 2 || codec == Codec::H264 && !unit.is_empty() {
            units.push(unit);
        }
        rest = after;
    }
    units
}

/// Splits a frame whose NAL units are separated by Annex B start codes (`00 00 01`, or `00 00 00
/// 01`: the extra leading zero is trimmed as a trailing zero of the unit before it).
fn annexb_units(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i..i + 3] == [0, 0, 1] {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut units = Vec::new();
    for (k, &start) in starts.iter().enumerate() {
        // Up to the next start code, or the end. A trailing stop bit means a valid unit never ends
        // in zero, so trailing zeros are a 4-byte start code's leading zero, or padding.
        let end = starts.get(k + 1).map_or(data.len(), |&next| next - 3);
        let mut unit = &data[start..end];
        while let [rest @ .., 0] = unit {
            unit = rest;
        }
        if !unit.is_empty() {
            units.push(unit);
        }
    }
    units
}

pub fn range(end: Option<f64>) -> String {
    let end = end.map(|end| format!("{end:.3}")).unwrap_or_default();
    format!("npt=0.000-{end}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video(codec: Codec, parameters: &[&[u8]]) -> Video {
        Video {
            codec,
            parameters: parameters.iter().map(|unit| unit.to_vec()).collect(),
            framing: Framing::Avcc(4),
            timescale: 1000,
            frames: Vec::new(),
            duration: 0,
            is_cut_off: false,
        }
    }

    #[test]
    fn timestamps_wrap_and_do_not_drift() {
        assert_eq!(ticks(1001, 30_000), 3003);
        assert_eq!(ticks(-1, 1000), 90u32.wrapping_neg());
        // A month of looping.
        let month = 30 * 86_400 * 1000;
        assert_eq!(ticks(month, 1000), (month * 90) as u32);
    }

    #[test]
    fn keyframes_get_parameters_once_and_after_the_delimiter() {
        let video = video(Codec::H264, &[&[0x67, 1, 2, 3], &[0x68, 1, 2, 3]]);
        let kinds = |data: &[u8], is_keyframe| -> Vec<u8> {
            let units = units(&video, data, is_keyframe);
            units.iter().map(|unit| unit[0] & 0x1f).collect()
        };
        let plain = [0, 0, 0, 2, 9, 0xf0, 0, 0, 0, 2, 0x65, 1];
        assert_eq!(kinds(&plain, true), [9, 7, 8, 5]);
        assert_eq!(kinds(&plain, false), [9, 5]);
        let complete = [0, 0, 0, 2, 0x67, 1, 0, 0, 0, 2, 0x65, 1];
        assert_eq!(kinds(&complete, true), [7, 5]);
        // A wrong length must not panic.
        assert_eq!(kinds(&[0, 0, 1, 0, 0x41, 1], false), [1]);
    }

    #[test]
    fn big_units_are_split_and_marked() {
        for (codec, first, header) in
            [(Codec::H264, [0x65, 7], vec![0x7c]), (Codec::H265, [0x26, 1], vec![0x62, 1])]
        {
            let mut unit = first.to_vec();
            unit.extend((0..4000).map(|n| n as u8));
            let mut out = Vec::new();
            Packetizer::new(codec, (0, 1), 5, 65535).frame(&mut out, &[&unit], 9);

            let (mut rest, mut joined, mut seen) = (&out[..], Vec::<u8>::new(), Vec::new());
            while !rest.is_empty() {
                let size = usize::from(u16::from_be_bytes([rest[2], rest[3]]));
                let packet = &rest[4..4 + size];
                assert!(size <= 12 + MAX_PAYLOAD);
                assert_eq!(packet[12..12 + header.len()], header);
                let part = &packet[12 + header.len()..];
                seen.push((packet[1] >> 7, packet[3], part[0] >> 6));
                joined.extend(&part[1..]);
                rest = &rest[4 + size..];
            }
            // Marker on the last packet, numbers that wrap, start and end flags.
            assert_eq!(seen, [(0, 255, 2), (0, 0, 0), (1, 1, 1)]);
            assert_eq!(joined, unit[header.len()..]);
        }
    }
}
