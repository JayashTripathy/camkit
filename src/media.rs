//! Puts video frames back together from RTP packets.

use crate::sdp::Track;
use std::collections::VecDeque;
use tokio::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    H265,
    /// Frames are counted but not looked into.
    Other,
}

impl Codec {
    /// The type of a NAL unit.
    pub fn kind(self, unit: &[u8]) -> u8 {
        match (self, unit) {
            (Codec::H264, [first, ..]) => first & 0x1f,
            (Codec::H265, [first, ..]) => first >> 1 & 0x3f,
            _ => 255,
        }
    }

    /// The types of VPS (H.265 only), SPS and PPS units.
    pub fn parameter_kinds(self) -> &'static [u8] {
        match self {
            Codec::H264 => &[7, 8],
            Codec::H265 => &[32, 33, 34],
            Codec::Other => &[],
        }
    }

    pub fn sps_kind(self) -> u8 {
        match self {
            Codec::H264 => 7,
            _ => 33,
        }
    }
}

pub struct Frame {
    /// NAL units. Empty for other codecs.
    pub units: Vec<Vec<u8>>,
    /// When to show it, in ticks of the track's clock since the first frame.
    pub time: i64,
    pub is_keyframe: bool,
    /// Some of it was lost.
    pub is_damaged: bool,
    /// Size of its packets' contents.
    pub bytes: usize,
    /// When its last packet came.
    pub at: Instant,
}

pub struct Receiver {
    codec: Codec,
    /// What a decoder needs before the first frame, as last sent.
    pub parameters: Vec<Vec<u8>>,
    /// Packets that never came.
    pub lost: u64,
    sequence: Option<u16>,
    /// Packets in a row that seemed too late.
    late: u32,
    timestamp: Option<u32>,
    time: i64,
    frame: Option<Frame>,
    /// A NAL unit of which the end is still to come.
    partial: Vec<u8>,
    ready: VecDeque<Frame>,
}

impl Receiver {
    pub fn new(track: &Track) -> Self {
        Self {
            codec: match track.encoding.as_str() {
                "H264" => Codec::H264,
                "H265" => Codec::H265,
                _ => Codec::Other,
            },
            parameters: track.parameters(),
            lost: 0,
            sequence: None,
            late: 0,
            timestamp: None,
            time: 0,
            frame: None,
            partial: Vec::new(),
            ready: VecDeque::new(),
        }
    }

    pub fn codec(&self) -> Codec {
        self.codec
    }

    /// The next complete frame. One is complete when a packet of another comes: the marker that
    /// should say so is wrong in too many cameras.
    pub fn next(&mut self) -> Option<Frame> {
        self.ready.pop_front()
    }

    /// After the last packet, completes the last frame.
    pub fn finish(&mut self) {
        let Some(mut frame) = self.frame.take() else {
            return;
        };
        frame.is_damaged |= !self.partial.is_empty();
        self.partial.clear();
        if self.codec == Codec::Other {
            frame.is_keyframe = true;
            self.ready.push_back(frame);
            return;
        }
        for kind in self.codec.parameter_kinds() {
            let is_it = |unit: &Vec<u8>| self.codec.kind(unit) == *kind;
            if frame.units.iter().any(is_it) {
                self.parameters.retain(|unit| !is_it(unit));
                let new = frame.units.iter().filter(|unit| is_it(unit));
                self.parameters.extend(new.cloned());
            }
        }
        let codec = self.codec;
        let kinds = || frame.units.iter().map(|unit| codec.kind(unit));
        let has_picture = match codec {
            Codec::H264 => kinds().any(|kind| matches!(kind, 1..=5)),
            _ => kinds().any(|kind| kind < 32),
        };
        frame.is_keyframe = match codec {
            Codec::H264 => kinds().any(|kind| kind == 5),
            _ => kinds().any(|kind| matches!(kind, 16..=21)),
        };
        // Some cameras send parameters on their own.
        if has_picture || frame.is_damaged {
            self.ready.push_back(frame);
        }
    }

    pub fn push(&mut self, packet: &[u8], at: Instant) {
        let Some((header, payload)) = split(packet) else {
            return;
        };
        let sequence = u16::from_be_bytes([header[2], header[3]]);
        let timestamp = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
        let mut is_gap = false;
        if let Some(last) = self.sequence {
            match sequence.wrapping_sub(last) {
                1 => {}
                // Twice, or too late to use. If late, it was counted as lost, and for us it is.
                // But if they all are, the camera started counting again.
                0 | 0x8000.. if self.late < 100 => {
                    self.late += 1;
                    return;
                }
                ahead => {
                    is_gap = true;
                    // A jump this big is a new start, not loss.
                    if (1..3000).contains(&ahead) {
                        self.lost += u64::from(ahead) - 1;
                    }
                }
            }
        }
        self.sequence = Some(sequence);
        self.late = 0;
        if is_gap {
            // What is missing may be from either frame.
            self.partial.clear();
            if let Some(frame) = &mut self.frame {
                frame.is_damaged = true;
            }
        }
        if self.timestamp != Some(timestamp) {
            self.finish();
            let last = self.timestamp.replace(timestamp).unwrap_or(timestamp);
            self.time += i64::from(timestamp.wrapping_sub(last) as i32);
        }
        let frame = self.frame.get_or_insert(Frame {
            units: Vec::new(),
            time: self.time,
            is_keyframe: false,
            is_damaged: is_gap,
            bytes: 0,
            at,
        });
        frame.at = at;
        frame.bytes += payload.len();
        match self.codec {
            Codec::H264 => unpack_h264(payload, frame, &mut self.partial),
            Codec::H265 => unpack_h265(payload, frame, &mut self.partial),
            Codec::Other => {}
        }
    }
}

/// An RTP packet's header and contents.
fn split(packet: &[u8]) -> Option<(&[u8], &[u8])> {
    let (header, mut rest) = packet.split_at_checked(12)?;
    if header[0] >> 6 != 2 {
        return None;
    }
    rest = rest.get(usize::from(header[0] & 0xf) * 4..)?;
    if header[0] & 0x10 != 0 {
        let words = u16::from_be_bytes([*rest.get(2)?, *rest.get(3)?]);
        rest = rest.get(4 + usize::from(words) * 4..)?;
    }
    if header[0] & 0x20 != 0 {
        let padding = usize::from(*rest.last()?);
        rest = rest.get(..rest.len().checked_sub(padding)?)?;
    }
    Some((header, rest))
}

fn unpack_h264(payload: &[u8], frame: &mut Frame, partial: &mut Vec<u8>) {
    match payload {
        [first, rest @ ..] if first & 0x1f == 24 => unpack_several(rest, frame),
        [first, flags, rest @ ..] if first & 0x1f == 28 => {
            unpack_part(*flags, &[first & 0xe0 | flags & 0x1f], rest, frame, partial);
        }
        [first, ..] if matches!(first & 0x1f, 1..=23) => frame.units.push(payload.to_vec()),
        _ => {}
    }
}

fn unpack_h265(payload: &[u8], frame: &mut Frame, partial: &mut Vec<u8>) {
    match payload {
        [first, _, rest @ ..] if first >> 1 & 0x3f == 48 => unpack_several(rest, frame),
        [first, second, flags, rest @ ..] if first >> 1 & 0x3f == 49 => {
            let header = [first & 0x81 | (flags & 0x3f) << 1, *second];
            unpack_part(*flags, &header, rest, frame, partial);
        }
        [_, _, ..] => frame.units.push(payload.to_vec()),
        _ => {}
    }
}

/// Several small units in one packet, each after its size.
fn unpack_several(mut rest: &[u8], frame: &mut Frame) {
    while let [high, low, after @ ..] = rest {
        let size = usize::from(u16::from_be_bytes([*high, *low]));
        let Some((unit, after)) = after.split_at_checked(size) else {
            frame.is_damaged = true;
            return;
        };
        if unit.len() > 1 {
            frame.units.push(unit.to_vec());
        }
        rest = after;
    }
}

/// One of the parts of a big unit.
fn unpack_part(flags: u8, header: &[u8], part: &[u8], frame: &mut Frame, partial: &mut Vec<u8>) {
    if flags & 0x80 != 0 {
        frame.is_damaged |= !partial.is_empty();
        partial.clear();
        partial.extend(header);
    } else if partial.is_empty() {
        // The start was lost.
        frame.is_damaged = true;
        return;
    }
    partial.extend(part);
    if flags & 0x40 != 0 {
        frame.units.push(std::mem::take(partial));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sdp;

    fn receiver(encoding: &str) -> Receiver {
        let sdp = format!("m=video 0 RTP/AVP 96\na=rtpmap:96 {encoding}/90000");
        Receiver::new(&sdp::parse(&sdp)[0])
    }

    fn packet(sequence: u16, timestamp: u32, payload: &[u8]) -> Vec<u8> {
        let mut packet = vec![0x80, 96];
        packet.extend(sequence.to_be_bytes());
        packet.extend(timestamp.to_be_bytes());
        packet.extend([0; 4]);
        packet.extend(payload);
        packet
    }

    fn receive(encoding: &str, packets: &[(u16, u32, &[u8])]) -> (Vec<Frame>, Receiver) {
        let mut receiver = receiver(encoding);
        for (sequence, timestamp, payload) in packets {
            receiver.push(&packet(*sequence, *timestamp, payload), Instant::now());
        }
        receiver.finish();
        let frames = std::iter::from_fn(|| receiver.next()).collect();
        (frames, receiver)
    }

    #[test]
    fn h264_in_every_kind_of_packet() {
        let (frames, receiver) = receive(
            "H264",
            &[
                // SPS and PPS together, alone in their own "frame".
                (65534, u32::MAX, &[24, 0, 2, 0x67, 1, 0, 2, 0x68, 2]),
                (65535, 10, &[0x7c, 0x85, 1]),
                (0, 10, &[0x7c, 0x05, 2]),
                (1, 10, &[0x7c, 0x45, 3]),
                (2, 20, &[0x41, 4]),
            ],
        );
        assert_eq!(receiver.parameters, [[0x67, 1], [0x68, 2]]);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].units, [[0x65, 1, 2, 3]]);
        assert!(frames[0].is_keyframe && !frames[1].is_keyframe);
        assert_eq!((frames[0].time, frames[1].time), (11, 21));
        assert!(!frames[0].is_damaged && receiver.lost == 0);
    }

    #[test]
    fn h265_in_every_kind_of_packet() {
        let (frames, _) = receive(
            "H265",
            &[
                (1, 0, &[48 << 1, 1, 0, 3, 0x42, 1, 9, 0, 3, 0x44, 1, 9]),
                (2, 0, &[49 << 1, 1, 0x80 | 19, 1]),
                (3, 0, &[49 << 1, 1, 0x40 | 19, 2]),
                (4, 5, &[1 << 1, 1, 3]),
            ],
        );
        assert_eq!(frames[0].units[2], [19 << 1, 1, 1, 2]);
        assert!(frames[0].is_keyframe && !frames[1].is_keyframe);
    }

    #[test]
    fn loss_is_counted_and_marks_frames() {
        let start: &[u8] = &[0x7c, 0x85, 1];
        let end: &[u8] = &[0x7c, 0x45, 3];
        let (frames, receiver) = receive(
            "H264",
            &[
                (1, 0, start),
                (3, 0, end),
                (2, 0, end), // Too late.
                (4, 9, &[0x41, 1]),
                (4, 9, &[0x41, 1]), // Twice.
                (6, 18, &[0x41, 1]),
                (7, 27, &[0x41, 1]),
            ],
        );
        assert_eq!(receiver.lost, 2);
        let damaged: Vec<bool> = frames.iter().map(|frame| frame.is_damaged).collect();
        assert_eq!(damaged, [true, true, true, false]);
        assert_eq!(frames[1].units.len(), 1);
    }

    #[test]
    fn damaged_packets_do_not_panic() {
        for encoding in ["H264", "H265", "JPEG"] {
            let mut receiver = receiver(encoding);
            let whole = packet(1, 1, &[24, 0, 9, 1]);
            for first in 0..=255u8 {
                for size in 0..whole.len() {
                    let mut packet = whole[..size].to_vec();
                    packet.iter_mut().take(1).for_each(|b| *b = first);
                    packet.iter_mut().skip(12).take(1).for_each(|b| *b = first);
                    receiver.push(&packet, Instant::now());
                    packet.iter_mut().take(1).for_each(|b| *b = 0x80);
                    receiver.push(&packet, Instant::now());
                }
            }
            receiver.finish();
        }
    }
}
