//! Reads a raw H.264 or H.265 elementary stream (Annex B): NAL units separated by start codes,
//! with no container and so no timing. Frames are grouped into access units, and timed from a
//! frame rate given on the command line, because the stream itself does not say.

use super::mp4::{Frame, Framing, Video};
use crate::media::Codec;
use std::path::Path;

type Result<T> = std::result::Result<T, String>;

/// One NAL unit found in the stream.
struct Nal {
    /// Where its start code begins in the file.
    code: usize,
    /// Where its header byte begins, just after the start code.
    header: usize,
    /// Just past its last byte (the next start code, or the end).
    end: usize,
    kind: u8,
    is_slice: bool,
    /// The first slice of a new picture, so a new access unit.
    first_slice: bool,
}

/// One access unit: a whole frame, as a range of the file.
struct Unit {
    offset: usize,
    end: usize,
    is_keyframe: bool,
}

pub fn open(path: &Path, hint: Option<Codec>, fps: f64) -> Result<Video> {
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    parse(&data, hint, fps)
}

fn parse(data: &[u8], hint: Option<Codec>, fps: f64) -> Result<Video> {
    let starts = start_codes(data);
    if starts.is_empty() {
        return Err("not a raw H.264 or H.265 stream: it has no start codes".into());
    }
    let codec = hint.unwrap_or_else(|| sniff(data, &starts));
    let nals = classify(data, &starts, codec);

    // Group NAL units into access units. A unit begins when, after a picture has started, a new
    // picture's first slice arrives, or any non-slice (a delimiter, parameters or SEI) does
    // (H.264 7.4.1.2.3). Keyframes are the ones with an IDR (H.264) or IRAP (H.265) slice.
    let mut units = Vec::new();
    let mut parameters: Vec<Vec<u8>> = Vec::new();
    let (mut start, mut has_slice, mut is_keyframe) = (None, false, false);
    for nal in &nals {
        if has_slice && (!nal.is_slice || nal.first_slice) {
            units.push(Unit { offset: start.take().unwrap(), end: nal.code, is_keyframe });
            (has_slice, is_keyframe) = (false, false);
        }
        start.get_or_insert(nal.code);
        has_slice |= nal.is_slice;
        is_keyframe |= match codec {
            Codec::H264 => nal.kind == 5,
            _ => matches!(nal.kind, 16..=21),
        };
        if codec.parameter_kinds().contains(&nal.kind) {
            let unit = trim(&data[nal.header..nal.end]);
            if unit.len() > 3 && !parameters.iter().any(|p| p == unit) {
                parameters.push(unit.to_vec());
            }
        }
    }
    if let Some(offset) = start {
        units.push(Unit { offset, end: data.len(), is_keyframe });
    }

    // Playback starts at a keyframe, so drop whatever comes before the first one.
    let first = units
        .iter()
        .position(|unit| unit.is_keyframe)
        .ok_or("no keyframe in the stream: nothing can be played from the start")?;
    let units = &units[first..];
    // 90 kHz is the RTP clock, so frame times land on whole ticks with no drift.
    let timescale = 90_000;
    let tick = |frame: usize| (frame as f64 * f64::from(timescale) / fps).round() as i64;
    let frames = units
        .iter()
        .enumerate()
        .map(|(i, unit)| Frame {
            offset: unit.offset as u64,
            size: (unit.end - unit.offset).min(u32::MAX as usize) as u32,
            dts: tick(i),
            pts: tick(i),
            is_keyframe: unit.is_keyframe,
        })
        .collect();
    Ok(Video {
        codec,
        parameters,
        framing: Framing::AnnexB,
        timescale,
        frames,
        duration: tick(units.len()),
        is_cut_off: false,
    })
}

/// Where each start code (`00 00 01`) begins in the file. A 4-byte `00 00 00 01` is a 3-byte one
/// with an extra leading zero, which the unit before it keeps as a trailing zero.
fn start_codes(data: &[u8]) -> Vec<usize> {
    let mut codes = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i..i + 3] == [0, 0, 1] {
            codes.push(i);
            i += 3;
        } else {
            i += 1;
        }
    }
    codes
}

/// H.265 if a VPS unit turns up early, which H.264 has no equivalent of. Its two-byte header is
/// `0x40` (type 32, layer 0) then a non-zero temporal id; an H.264 header is one byte, and no real
/// stream starts a unit with `0x40` (an unspecified type), so the pair is a safe signal.
fn sniff(data: &[u8], starts: &[usize]) -> Codec {
    for &code in starts.iter().take(32) {
        if let [0x40, second, ..] = data[code + 3..] {
            if second & 0x07 != 0 {
                return Codec::H265;
            }
        }
    }
    Codec::H264
}

fn classify(data: &[u8], starts: &[usize], codec: Codec) -> Vec<Nal> {
    starts
        .iter()
        .enumerate()
        .map(|(j, &code)| {
            let header = code + 3;
            let end = starts.get(j + 1).copied().unwrap_or(data.len());
            let kind = codec.kind(&data[header..]);
            let (is_slice, bit) = match codec {
                Codec::H264 => (matches!(kind, 1..=5), header + 1),
                _ => (kind < 32, header + 2),
            };
            // The slice header's first bit is first_mb_in_slice (H.264), where a new picture reads
            // as a set bit, or first_slice_segment_in_pic_flag (H.265).
            let first_slice = is_slice && data.get(bit).is_some_and(|b| b & 0x80 != 0);
            Nal { code, header, end, kind, is_slice, first_slice }
        })
        .collect()
}

/// A valid NAL unit ends in a stop bit, never a zero, so trailing zeros are padding or the leading
/// zero of the next 4-byte start code.
fn trim(mut unit: &[u8]) -> &[u8] {
    while let [rest @ .., 0] = unit {
        unit = rest;
    }
    unit
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A NAL unit after a start code: a 4-byte one before a keyframe, a 3-byte one otherwise.
    fn nal(keyframe: bool, header: &[u8]) -> Vec<u8> {
        let mut unit = if keyframe { vec![0, 0, 0, 1] } else { vec![0, 0, 1] };
        unit.extend(header);
        unit.extend([0x11, 0x22, 0x33]); // Some payload, ending non-zero.
        unit
    }

    #[test]
    fn groups_nal_units_into_access_units_and_times_them() {
        // SPS, PPS, an IDR picture, then two P pictures: three frames, the first a keyframe.
        let mut stream = Vec::new();
        for unit in [
            nal(true, &[0x67]),        // SPS
            nal(false, &[0x68]),       // PPS
            nal(false, &[0x65, 0x80]), // IDR slice, first_mb_in_slice 0
            nal(false, &[0x41, 0x80]), // P slice, new picture
            nal(false, &[0x41, 0x80]), // P slice, new picture
        ] {
            stream.extend(unit);
        }
        let video = parse(&stream, Some(Codec::H264), 30.0).unwrap();

        assert_eq!(video.codec, Codec::H264);
        assert_eq!(video.framing, Framing::AnnexB);
        assert_eq!(video.parameters.len(), 2); // SPS and PPS.
        let keyframes: Vec<bool> = video.frames.iter().map(|f| f.is_keyframe).collect();
        assert_eq!(keyframes, [true, false, false]);
        let times: Vec<i64> = video.frames.iter().map(|f| f.dts).collect();
        assert_eq!(times, [0, 3000, 6000]); // 90 kHz / 30 fps = 3000 ticks a frame.
        assert_eq!(video.duration, 9000);
    }

    #[test]
    fn detects_h265_by_its_vps() {
        // A VPS (type 32) exists only in H.265; its header is 0x40 then a non-zero temporal id.
        let mut stream = nal(false, &[0x40, 0x01]); // VPS
        stream.extend(nal(true, &[0x26, 0x01, 0x80])); // IDR_W_RADL (type 19) slice
        let video = parse(&stream, None, 25.0).unwrap();
        assert_eq!(video.codec, Codec::H265);
        assert_eq!(video.frames.len(), 1);
        assert!(video.frames[0].is_keyframe);
    }

    #[test]
    fn a_stream_without_a_keyframe_is_refused() {
        let mut stream = nal(false, &[0x67]); // SPS, but no IDR anywhere.
        stream.extend(nal(false, &[0x41, 0x80]));
        assert!(parse(&stream, Some(Codec::H264), 25.0).is_err());
        assert!(parse(&[1, 2, 3, 4], Some(Codec::H264), 25.0).is_err()); // No start codes.
    }
}
