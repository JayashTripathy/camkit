//! Finds the video frames in a Matroska or WebM file, without decoding them.
//!
//! The container is EBML: nested elements, each a variable-length id then a variable-length size.
//! H.264 and H.265 are stored just as in MP4 — length-prefixed NAL units, with the decoder's
//! parameters in the track's `CodecPrivate` — so the same readers and RTP code serve both. Other
//! codecs a `.webm` may hold (VP8, VP9, AV1) have no RTP payload format here and are refused.

use super::mp4::{parse_avcc, parse_hvcc, Frame, Framing, Video};
use crate::media::Codec;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

// Element ids, each including its length-marker bits, as Matroska writes them.
const SEGMENT: u64 = 0x1853_8067;
const INFO: u64 = 0x1549_A966;
const TIMECODE_SCALE: u64 = 0x2A_D7_B1;
const TRACKS: u64 = 0x1654_AE6B;
const TRACK_ENTRY: u64 = 0xAE;
const TRACK_NUMBER: u64 = 0xD7;
const TRACK_TYPE: u64 = 0x83;
const CODEC_ID: u64 = 0x86;
const CODEC_PRIVATE: u64 = 0x63A2;
const DEFAULT_DURATION: u64 = 0x23_E3_83;
const CLUSTER: u64 = 0x1F43_B675;
const CLUSTER_TIMECODE: u64 = 0xE7;
const SIMPLE_BLOCK: u64 = 0xA3;
const BLOCK_GROUP: u64 = 0xA0;
const BLOCK: u64 = 0xA1;
const REFERENCE_BLOCK: u64 = 0xFB;

type Result<T> = std::result::Result<T, String>;

/// A frame as the clusters give it, before its decode time is worked out.
struct Block {
    offset: u64,
    size: u32,
    /// When to show it, in `TimecodeScale` units (the same as the video's clock ticks).
    time: i64,
    is_keyframe: bool,
}

struct Track {
    number: u64,
    codec: Codec,
    parameters: Vec<Vec<u8>>,
    length_size: usize,
    /// Nanoseconds a frame lasts, if the track says.
    frame_ns: Option<u64>,
}

pub fn open(path: &Path) -> Result<Video> {
    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let length = file.metadata().map_err(|e| e.to_string())?.len();
    read(&mut file, length)
}

/// Reads a whole Matroska file held in memory, e.g. one a test built.
#[cfg(test)]
fn read_bytes(bytes: &[u8]) -> Result<Video> {
    read(&mut std::io::Cursor::new(bytes), bytes.len() as u64)
}

fn read(file: &mut (impl Read + Seek), length: u64) -> Result<Video> {
    let mut reader = Reader { file, pos: 0, length };
    // The EBML header comes first; skip it and anything else until the one Segment.
    let segment_end = loop {
        match reader.element(length)? {
            Some((SEGMENT, end)) => break end,
            Some((_, end)) => reader.seek_to(end)?,
            None => return Err("not a Matroska or WebM file: it has no segment".into()),
        }
    };

    let mut timecode_scale = 1_000_000; // Nanoseconds per tick; the Matroska default.
    let mut track: Option<Track> = None;
    let mut blocks = Vec::new();
    let mut is_cut_off = false;
    while reader.pos < segment_end {
        let start = reader.pos;
        let Some((id, end)) = reader.element(segment_end)? else { break };
        if id == CLUSTER {
            // A cluster of unknown size runs to the next top-level element, not `end`, so let the
            // reader find where it stops rather than seeking past it.
            let found = track.as_ref().ok_or("the video track comes after the first cluster")?;
            if read_cluster(&mut reader, end, found.number, &mut blocks)? {
                is_cut_off = true;
                break;
            }
            continue;
        }
        match id {
            INFO => timecode_scale = read_info(&mut reader, end)?.unwrap_or(timecode_scale),
            TRACKS => track = read_tracks(&mut reader, end)?,
            _ => {}
        }
        reader.seek_to(end)?;
        if reader.pos <= start {
            return Err("damaged file: an element does not advance".into());
        }
    }

    let track = track.ok_or("there is no video in this file")?;
    finish(track, blocks, timecode_scale, is_cut_off)
}

/// Turns block times into frame times. Decode times run at an even cadence in storage order, while
/// each frame keeps its own presentation time, so B-frames play in the right order.
fn finish(
    track: Track,
    mut blocks: Vec<Block>,
    timecode_scale: u64,
    is_cut_off: bool,
) -> Result<Video> {
    // Playback starts at a keyframe, so drop whatever comes before the first one.
    let first = blocks
        .iter()
        .position(|block| block.is_keyframe)
        .ok_or("no keyframe in this file: nothing can be played from the start")?;
    blocks.drain(..first);
    let timescale = (1_000_000_000 / timecode_scale).max(1) as u32;

    // One frame's decode time: what the track declares, else the average gap between frames.
    let times: Vec<i64> = blocks.iter().map(|block| block.time).collect();
    let span = times.iter().max().zip(times.iter().min()).map(|(hi, lo)| hi - lo);
    let step = track
        .frame_ns
        .map(|ns| (ns / timecode_scale).max(1) as i64)
        .or_else(|| match (span, blocks.len()) {
            (Some(span), count) if count > 1 => Some((span / (count as i64 - 1)).max(1)),
            _ => None,
        })
        .unwrap_or(i64::from(timescale)); // One lone frame: a second will do.
    let base = times.iter().copied().min().unwrap_or(0);

    let frames = blocks
        .iter()
        .enumerate()
        .map(|(i, block)| Frame {
            offset: block.offset,
            size: block.size,
            dts: i as i64 * step,
            pts: block.time - base,
            is_keyframe: block.is_keyframe,
        })
        .collect();
    Ok(Video {
        codec: track.codec,
        parameters: track.parameters,
        framing: Framing::Avcc(track.length_size),
        timescale,
        frames,
        duration: blocks.len() as i64 * step,
        is_cut_off,
    })
}

fn read_info(reader: &mut Reader<impl Read + Seek>, end: u64) -> Result<Option<u64>> {
    let mut scale = None;
    while reader.pos < end {
        let Some((id, child)) = reader.element(end)? else { break };
        if id == TIMECODE_SCALE {
            scale = Some(reader.uint(child)?);
        }
        reader.seek_to(child)?;
    }
    Ok(scale)
}

fn read_tracks(reader: &mut Reader<impl Read + Seek>, end: u64) -> Result<Option<Track>> {
    while reader.pos < end {
        let Some((id, entry_end)) = reader.element(end)? else { break };
        if id == TRACK_ENTRY {
            if let Some(track) = read_track_entry(reader, entry_end)? {
                return Ok(Some(track));
            }
        }
        reader.seek_to(entry_end)?;
    }
    Ok(None)
}

fn read_track_entry(reader: &mut Reader<impl Read + Seek>, end: u64) -> Result<Option<Track>> {
    let (mut number, mut kind, mut codec_id, mut private, mut frame_ns) =
        (0, 0, Vec::new(), None, None);
    while reader.pos < end {
        let Some((id, child)) = reader.element(end)? else { break };
        match id {
            TRACK_NUMBER => number = reader.uint(child)?,
            TRACK_TYPE => kind = reader.uint(child)?,
            CODEC_ID => codec_id = reader.take(child)?,
            CODEC_PRIVATE => private = Some(reader.take(child)?),
            DEFAULT_DURATION => frame_ns = Some(reader.uint(child)?),
            _ => {}
        }
        reader.seek_to(child)?;
    }
    if kind != 1 {
        return Ok(None); // Not the video track.
    }
    // Name the codec first, so an unsupported one is explained rather than blamed on a missing
    // configuration it was never going to have.
    let codec = match codec_id.as_slice() {
        b"V_MPEG4/ISO/AVC" => Codec::H264,
        b"V_MPEGH/ISO/HEVC" => Codec::H265,
        other => {
            let name = String::from_utf8_lossy(other);
            let name = name.strip_prefix("V_").unwrap_or(&name);
            return Err(format!("the video is {name}, and only H.264 and H.265 are supported"));
        }
    };
    let private = private.ok_or("the video track has no codec configuration")?;
    let (parameters, length_size) = match codec {
        Codec::H264 => parse_avcc(&private)?,
        _ => parse_hvcc(&private)?,
    };
    Ok(Some(Track { number, codec, parameters, length_size, frame_ns }))
}

/// Reads one cluster's blocks for our track. Returns true if the file is cut off inside it.
fn read_cluster(
    reader: &mut Reader<impl Read + Seek>,
    end: u64,
    track: u64,
    blocks: &mut Vec<Block>,
) -> Result<bool> {
    let mut timecode = 0;
    while reader.pos < end {
        let start = reader.pos;
        let Some((id, child)) = reader.element(end)? else { break };
        // A cluster's own children all have short ids; a four-byte one is the next top-level
        // element, so the cluster has ended. This is how a cluster of unknown size is bounded.
        if id > 0xFF_FF_FF {
            reader.seek_to(start)?;
            return Ok(false);
        }
        match id {
            CLUSTER_TIMECODE => timecode = reader.uint(child)? as i64,
            SIMPLE_BLOCK => {
                if let Some(block) = reader.block(child, track, timecode)? {
                    if block.offset + u64::from(block.size) > reader.length {
                        return Ok(true);
                    }
                    blocks.push(block);
                }
            }
            BLOCK_GROUP => read_block_group(reader, child, track, timecode, blocks)?,
            _ => {}
        }
        reader.seek_to(child)?;
    }
    reader.seek_to(end)?;
    Ok(false)
}

fn read_block_group(
    reader: &mut Reader<impl Read + Seek>,
    end: u64,
    track: u64,
    timecode: i64,
    blocks: &mut Vec<Block>,
) -> Result<()> {
    let (mut block, mut referenced) = (None, false);
    while reader.pos < end {
        let Some((id, child)) = reader.element(end)? else { break };
        match id {
            BLOCK => block = reader.block(child, track, timecode)?,
            REFERENCE_BLOCK => referenced = true, // It predicts from another frame, so no keyframe.
            _ => {}
        }
        reader.seek_to(child)?;
    }
    if let Some(mut block) = block {
        block.is_keyframe = !referenced;
        if block.offset + u64::from(block.size) <= reader.length {
            blocks.push(block);
        }
    }
    Ok(())
}

/// Reads over a file, tracking the absolute position so block data can be found again on playback.
struct Reader<R> {
    file: R,
    pos: u64,
    length: u64,
}

impl<R: Read + Seek> Reader<R> {
    /// The next element's id and the position just past its body, or `None` at `limit`. Leaves the
    /// position at the body's start. A body of unknown size is taken to run to `limit`.
    fn element(&mut self, limit: u64) -> Result<Option<(u64, u64)>> {
        if self.pos >= limit || self.length - self.pos < 2 {
            return Ok(None);
        }
        let id = self.vint(true)?.ok_or_else(damaged)?;
        let size = self.vint(false)?;
        let end = match size {
            Some(size) => self.pos.checked_add(size).filter(|end| *end <= limit),
            None => Some(limit),
        };
        Ok(end.map(|end| (id, end)))
    }

    /// A variable-length integer: the id keeps its marker bit, a size has it stripped and all-ones
    /// means an unknown size.
    fn vint(&mut self, is_id: bool) -> Result<Option<u64>> {
        let first = self.byte()?;
        if first == 0 {
            return Err(damaged());
        }
        let len = first.leading_zeros() as usize + 1;
        if len > 8 || (is_id && len > 4) {
            return Err(damaged());
        }
        // The id keeps its marker bit; a size clears the first byte's marker and leading zeros.
        let mut value = u64::from(if is_id { first } else { first & (0xffu32 >> len) as u8 });
        for _ in 1..len {
            value = value << 8 | u64::from(self.byte()?);
        }
        let unknown = !is_id && value == (1 << (7 * len)) - 1;
        Ok((!unknown).then_some(value))
    }

    /// A block's frame, if it is for `track` and uses no lacing. Leaves the position at its data.
    fn block(&mut self, end: u64, track: u64, cluster: i64) -> Result<Option<Block>> {
        let number = self.vint(false)?.ok_or_else(damaged)?;
        let relative = i64::from(i16::from_be_bytes([self.byte()?, self.byte()?]));
        let flags = self.byte()?;
        if flags & 0x06 != 0 {
            return Err(
                "this file laces several frames into one block, which is not supported".into()
            );
        }
        if number != track {
            return Ok(None);
        }
        let offset = self.pos;
        let size = end.saturating_sub(offset).min(u32::MAX.into()) as u32;
        Ok(Some(Block { offset, size, time: cluster + relative, is_keyframe: flags & 0x80 != 0 }))
    }

    fn byte(&mut self) -> Result<u8> {
        let mut byte = [0];
        self.file.read_exact(&mut byte).map_err(|e| e.to_string())?;
        self.pos += 1;
        Ok(byte[0])
    }

    /// The body of a leaf element as bytes.
    fn take(&mut self, end: u64) -> Result<Vec<u8>> {
        let size = end.checked_sub(self.pos).ok_or_else(damaged)? as usize;
        let mut body = vec![0; size];
        self.file.read_exact(&mut body).map_err(|e| e.to_string())?;
        self.pos = end;
        Ok(body)
    }

    /// The body of a leaf element as a big-endian unsigned integer.
    fn uint(&mut self, end: u64) -> Result<u64> {
        Ok(self.take(end)?.iter().fold(0, |n, &b| n << 8 | u64::from(b)))
    }

    fn seek_to(&mut self, pos: u64) -> Result<()> {
        if pos != self.pos {
            self.file.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
            self.pos = pos;
        }
        Ok(())
    }
}

fn damaged() -> String {
    "damaged file: a variable-length integer does not fit".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One EBML element: its id (as its canonical bytes), a length, then the body.
    fn element(id: u64, body: &[u8]) -> Vec<u8> {
        let bytes = (64 - id.leading_zeros()).div_ceil(8); // The id's canonical width, 1..=4.
        let mut out = id.to_be_bytes()[8 - bytes as usize..].to_vec();
        out.extend(match body.len() {
            n if n < 0x7f => vec![0x80 | n as u8],
            n => vec![0x40 | (n >> 8) as u8, n as u8],
        });
        out.extend(body);
        out
    }

    /// An element of unknown size (its length is all-ones), as a streamed file writes a cluster.
    fn element_unknown(id: u64, body: &[u8]) -> Vec<u8> {
        let bytes = (64 - id.leading_zeros()).div_ceil(8);
        let mut out = id.to_be_bytes()[8 - bytes as usize..].to_vec();
        out.push(0xff);
        out.extend(body);
        out
    }

    fn block(relative: i16, keyframe: bool, data: &[u8]) -> Vec<u8> {
        let mut body = vec![0x81]; // Track number 1, as a variable-length integer.
        body.extend(relative.to_be_bytes());
        body.push(if keyframe { 0x80 } else { 0 });
        body.extend(data);
        element(SIMPLE_BLOCK, &body)
    }

    /// An H.264 track with one SPS and one PPS, lengths four bytes each.
    const AVCC: &[u8] =
        &[1, 0x42, 0, 0x1e, 0xff, 0xe1, 0, 4, 0x67, 0x42, 0, 0x1e, 1, 0, 4, 0x68, 0xce, 0x38, 0x80];

    fn file(codec_id: &[u8], private: Option<&[u8]>, cluster: &[u8]) -> Vec<u8> {
        let mut entry = element(TRACK_NUMBER, &[1]);
        entry.extend(element(TRACK_TYPE, &[1])); // Video.
        entry.extend(element(CODEC_ID, codec_id));
        if let Some(private) = private {
            entry.extend(element(CODEC_PRIVATE, private));
        }
        entry.extend(element(DEFAULT_DURATION, &[0x02, 0x62, 0x5a, 0])); // 40 ms = 25 fps.
        let mut segment = element(INFO, &element(TIMECODE_SCALE, &[0x0f, 0x42, 0x40])); // 1 ms.
        segment.extend(element(TRACKS, &element(TRACK_ENTRY, &entry)));
        segment.extend(element(CLUSTER, cluster));
        let mut out = element(0x1A45_DFA3, &[]); // An EBML header, to be skipped.
        out.extend(element(SEGMENT, &segment));
        out
    }

    #[test]
    fn reads_frames_times_and_keyframes() {
        let mut cluster = element(CLUSTER_TIMECODE, &[0]);
        cluster.extend(block(0, true, &[0, 0, 0, 1, 0x65]));
        cluster.extend(block(40, false, &[0, 0, 0, 1, 0x41]));
        let video = read_bytes(&file(b"V_MPEG4/ISO/AVC", Some(AVCC), &cluster)).unwrap();

        assert_eq!(video.codec, Codec::H264);
        assert_eq!(video.framing, Framing::Avcc(4));
        assert_eq!(video.parameters.len(), 2); // The SPS and PPS from the avcC record.
        assert_eq!(video.timescale, 1000); // 1 ms a tick.
        let keyframes: Vec<bool> = video.frames.iter().map(|f| f.is_keyframe).collect();
        assert_eq!(keyframes, [true, false]);
        // Decode times come from the 40 ms default duration; presentation times from the blocks.
        assert_eq!(video.frames.iter().map(|f| f.dts).collect::<Vec<_>>(), [0, 40]);
        assert_eq!(video.frames.iter().map(|f| f.pts).collect::<Vec<_>>(), [0, 40]);
        assert_eq!(video.duration, 80);
    }

    #[test]
    fn an_unsupported_codec_is_named() {
        let cluster = element(CLUSTER_TIMECODE, &[0]);
        let error = read_bytes(&file(b"V_VP9", None, &cluster)).err().unwrap();
        assert!(error.contains("VP9"), "{error}");
    }

    #[test]
    fn reads_across_clusters_of_unknown_size() {
        // Two clusters whose lengths are not given, as a streamed file writes them.
        let mut first = element(CLUSTER_TIMECODE, &[0]);
        first.extend(block(0, true, &[0, 0, 0, 1, 0x65]));
        let mut second = element(CLUSTER_TIMECODE, &[40]);
        second.extend(block(0, false, &[0, 0, 0, 1, 0x41]));

        let mut entry = element(TRACK_NUMBER, &[1]);
        entry.extend(element(TRACK_TYPE, &[1]));
        entry.extend(element(CODEC_ID, b"V_MPEG4/ISO/AVC"));
        entry.extend(element(CODEC_PRIVATE, AVCC));
        let mut segment = element(TRACKS, &element(TRACK_ENTRY, &entry));
        segment.extend(element_unknown(CLUSTER, &first));
        segment.extend(element_unknown(CLUSTER, &second));
        let bytes = element(SEGMENT, &segment);

        let video = read_bytes(&bytes).unwrap();
        assert_eq!(video.frames.len(), 2); // One from each cluster.
        assert_eq!(video.frames.iter().map(|f| f.pts).collect::<Vec<_>>(), [0, 40]);
    }

    #[test]
    fn a_stream_without_a_keyframe_is_refused() {
        let mut cluster = element(CLUSTER_TIMECODE, &[0]);
        cluster.extend(block(0, false, &[0, 0, 0, 1, 0x41]));
        assert!(read_bytes(&file(b"V_MPEG4/ISO/AVC", Some(AVCC), &cluster)).is_err());
    }
}
