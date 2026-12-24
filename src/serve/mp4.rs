//! Finds the video frames in an MP4 or MOV file, without decoding them.
//!
//! Handles ordinary files, whose index is in one `moov` box, and fragmented ones, where each
//! `moof` box indexes the piece after it. Every read is checked: a damaged file is an error.

use crate::media::Codec;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// How the NAL units of a stored frame are delimited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Framing {
    /// Each unit is preceded by a big-endian length of this many bytes (MP4, MOV, Matroska).
    Avcc(usize),
    /// Units are separated by Annex B start codes (a raw `.h264` or `.h265` stream).
    AnnexB,
}

pub struct Video {
    pub codec: Codec,
    /// VPS (H.265 only), SPS and PPS units: what a decoder needs before the first frame.
    pub parameters: Vec<Vec<u8>>,
    /// How the NAL units of a frame are delimited in the file.
    pub framing: Framing,
    /// Clock ticks per second, for all the times below.
    pub timescale: u32,
    /// In the order they are stored and decoded. The first is a keyframe at time 0.
    pub frames: Vec<Frame>,
    pub duration: i64,
    /// The file ends before its last frames, which were left out.
    pub is_cut_off: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Frame {
    pub offset: u64,
    pub size: u32,
    /// When to decode it. Never decreases.
    pub dts: i64,
    /// When to show it. Differs from `dts` in videos with B-frames.
    pub pts: i64,
    pub is_keyframe: bool,
}

/// A frame before its time is known: only how long it lasts, and how much later it is shown.
struct Entry {
    offset: u64,
    size: u32,
    duration: u32,
    delay: i32,
    is_keyframe: bool,
}

struct Track {
    id: u32,
    timescale: u32,
    codec: Codec,
    parameters: Vec<Vec<u8>>,
    length_size: usize,
    entries: Vec<Entry>,
}

#[derive(Clone, Copy, Default)]
struct Defaults {
    duration: u32,
    size: u32,
    flags: u32,
}

type Result<T> = std::result::Result<T, String>;

pub fn open(path: &Path) -> Result<Video> {
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let length = file.metadata().map_err(|e| e.to_string())?.len();
    read(&mut file, length)
}

/// Reads a whole MP4 held in memory, e.g. one the test source just generated.
#[cfg(test)]
pub fn read_bytes(bytes: &[u8]) -> Result<Video> {
    read(&mut std::io::Cursor::new(bytes), bytes.len() as u64)
}

fn read(file: &mut (impl Read + Seek), length: u64) -> Result<Video> {
    let mut track = None;
    let mut defaults = Defaults::default();
    let mut at = 0;
    while let Some((name, header, size)) = top_level_box(file, at, length)? {
        let end = at.saturating_add(size);
        if matches!(&name, b"moov" | b"moof") {
            if end > length {
                break; // Cut off in the middle of an index.
            }
            let mut body = vec![0; (size - header) as usize];
            file.read_exact(&mut body).map_err(|e| e.to_string())?;
            if &name == b"moov" {
                let found = find_video(&body)?;
                defaults = fragment_defaults(&body, found.id)?;
                track = Some(found);
            } else if let Some(track) = &mut track {
                read_fragment(&body, at, track, defaults)?;
            }
        }
        at = end;
    }
    let track = track.ok_or("not an MP4 or MOV file, or it is incomplete (it has no index)")?;
    finish(track, length)
}

/// Name, header length and whole length of the box at `at`; `None` at the end of the file.
fn top_level_box(
    file: &mut (impl Read + Seek),
    at: u64,
    length: u64,
) -> Result<Option<([u8; 4], u64, u64)>> {
    if length.saturating_sub(at) < 8 {
        return Ok(None);
    }
    let mut header = [0; 8];
    file.seek(SeekFrom::Start(at))
        .and_then(|_| file.read_exact(&mut header))
        .map_err(|e| e.to_string())?;
    let name = [header[4], header[5], header[6], header[7]];
    let (header_size, size) = match be32(&header) {
        0 => (8, length - at),
        1 => {
            let mut bytes = [0; 8];
            if file.read_exact(&mut bytes).is_err() {
                return Ok(None);
            }
            (16, u64::from_be_bytes(bytes))
        }
        size => (8, size.into()),
    };
    if size < header_size {
        return Err("damaged file: a box is smaller than its header".into());
    }
    Ok(Some((name, header_size, size)))
}

/// Turns durations into times, and drops frames that cannot be played.
fn finish(mut track: Track, length: u64) -> Result<Video> {
    let complete = track
        .entries
        .iter()
        .position(|e| e.offset.saturating_add(e.size.into()) > length)
        .unwrap_or(track.entries.len());
    let is_cut_off = complete < track.entries.len();
    track.entries.truncate(complete);

    // The last frame often has no duration, as nothing follows it.
    if let [.., before, last] = track.entries.as_mut_slice() {
        if last.duration == 0 {
            last.duration = before.duration;
        }
    }
    let mut dts = 0;
    let mut frames = Vec::with_capacity(track.entries.len());
    // Nothing before the first keyframe can be decoded.
    for entry in track.entries.iter().skip_while(|e| !e.is_keyframe) {
        frames.push(Frame {
            offset: entry.offset,
            size: entry.size,
            dts,
            pts: dts + i64::from(entry.delay),
            is_keyframe: entry.is_keyframe,
        });
        dts += i64::from(entry.duration);
    }
    if frames.is_empty() {
        return Err("no complete video frames in this file".into());
    }
    if dts == 0 || track.timescale == 0 {
        return Err("damaged file: the video has no duration".into());
    }
    Ok(Video {
        codec: track.codec,
        parameters: track.parameters,
        framing: Framing::Avcc(track.length_size),
        timescale: track.timescale,
        frames,
        duration: dts,
        is_cut_off,
    })
}

/// The first track with a video we can send.
fn find_video(moov: &[u8]) -> Result<Track> {
    let mut problem = None;
    for track in boxes(moov).filter(|b| &b.0 == b"trak").map(|b| b.1) {
        let mdia = child(track, b"mdia")?;
        if child(mdia, b"hdlr")?.get(8..12) != Some(b"vide") {
            continue;
        }
        match read_track(track, mdia) {
            Ok(track) => return Ok(track),
            // Another track may do: cover art, for example, is also stored as video.
            Err(e) => problem = problem.or(Some(e)),
        }
    }
    Err(problem.unwrap_or_else(|| "there is no video in this file".into()))
}

fn read_track(track: &[u8], mdia: &[u8]) -> Result<Track> {
    let mut tkhd = Fields(child(track, b"tkhd")?);
    let version = tkhd.u32()? >> 24;
    tkhd.take(if version == 1 { 16 } else { 8 })?;
    let id = tkhd.u32()?;
    let mut mdhd = Fields(child(mdia, b"mdhd")?);
    let version = mdhd.u32()? >> 24;
    mdhd.take(if version == 1 { 16 } else { 8 })?;
    let timescale = mdhd.u32()?;

    let stbl = child(child(mdia, b"minf")?, b"stbl")?;
    let (codec, parameters, length_size) = read_codec(child(stbl, b"stsd")?)?;
    Ok(Track { id, timescale, codec, parameters, length_size, entries: read_index(stbl)? })
}

fn read_codec(stsd: &[u8]) -> Result<(Codec, Vec<Vec<u8>>, usize)> {
    let mut fields = Fields(stsd);
    fields.take(4)?;
    if fields.u32()? > 1 {
        return Err("the video changes format partway, which is not supported".into());
    }
    let (name, entry) = boxes(fields.0).next().ok_or_else(damaged)?;
    let codec = match &name {
        b"avc1" | b"avc3" => Codec::H264,
        b"hvc1" | b"hev1" => Codec::H265,
        _ => {
            let name = String::from_utf8_lossy(&name);
            return Err(format!(
                "the video format is \"{}\", and only H.264 and H.265 are supported",
                name.trim()
            ));
        }
    };
    // The codec details follow 78 bytes of size, resolution and so on.
    let inside = entry.get(78..).ok_or_else(damaged)?;
    let (parameters, length_size) = match codec {
        Codec::H264 => parse_avcc(child(inside, b"avcC")?)?,
        _ => parse_hvcc(child(inside, b"hvcC")?)?,
    };
    Ok((codec, parameters, length_size))
}

/// Reads the SPS/PPS and NAL length size from an H.264 `avcC` record (an AVCDecoderConfiguration-
/// Record), as found in an MP4 `avcC` box or a Matroska track's `CodecPrivate`.
pub(super) fn parse_avcc(body: &[u8]) -> Result<(Vec<Vec<u8>>, usize)> {
    let mut avcc = Fields(body);
    avcc.take(4)?;
    let length_size = avcc.u8()? & 3;
    let mut parameters = Vec::new();
    for mask in [0x1f, 0xff] {
        for _ in 0..avcc.u8()? & mask {
            let size = avcc.u16()?;
            parameters.push(avcc.take(size.into())?.to_vec());
        }
    }
    parameters.retain(|unit| unit.len() > 3);
    Ok((parameters, usize::from(length_size) + 1))
}

/// The same for an H.265 `hvcC` record (an HEVCDecoderConfigurationRecord).
pub(super) fn parse_hvcc(body: &[u8]) -> Result<(Vec<Vec<u8>>, usize)> {
    let mut hvcc = Fields(body);
    hvcc.take(21)?;
    let length_size = hvcc.u8()? & 3;
    let mut parameters = Vec::new();
    for _ in 0..hvcc.u8()? {
        let kind = hvcc.u8()? & 0x3f;
        for _ in 0..hvcc.u16()? {
            let size = hvcc.u16()?;
            let unit = hvcc.take(size.into())?;
            if matches!(kind, 32..=34) {
                parameters.push(unit.to_vec());
            }
        }
    }
    parameters.retain(|unit| unit.len() > 3);
    Ok((parameters, usize::from(length_size) + 1))
}

/// The index of an ordinary file. It is empty in a fragmented one.
fn read_index(stbl: &[u8]) -> Result<Vec<Entry>> {
    let mut stsz = Fields(child(stbl, b"stsz")?);
    stsz.take(4)?;
    let same_size = stsz.u32()?;
    let count = stsz.u32()? as usize;
    if count == 0 {
        return Ok(Vec::new());
    }
    if same_size == 0 && stsz.0.len() / 4 < count {
        return Err(damaged());
    }

    let mut chunks = match child(stbl, b"stco") {
        Ok(stco) => table(stco, 4)?.map(|row| be32(row).into()).collect(),
        Err(_) => table(child(stbl, b"co64")?, 8)?
            .map(|row| u64::from(be32(row)) << 32 | u64::from(be32(&row[4..])))
            .collect::<Vec<u64>>(),
    }
    .into_iter()
    .zip(1u32..);
    let mut runs =
        table(child(stbl, b"stsc")?, 12)?.map(|row| (be32(row), be32(&row[4..]))).peekable();
    let mut durations = repeated(child(stbl, b"stts")?)?;
    let mut delays = child(stbl, b"ctts").ok().map(repeated).transpose()?;
    let mut keyframes = match child(stbl, b"stss") {
        Ok(stss) => Some(table(stss, 4)?.map(be32).peekable()),
        Err(_) => None, // Every frame is one.
    };

    let mut entries = Vec::new();
    let (mut at, mut left, mut per_chunk) = (0u64, 0, 0);
    for number in 1..=count as u32 {
        while left == 0 {
            let (offset, chunk) = chunks.next().ok_or_else(damaged)?;
            while let Some((_, frames)) = runs.next_if(|run| run.0 <= chunk) {
                per_chunk = frames;
            }
            (at, left) = (offset, per_chunk);
        }
        let size = match same_size {
            0 => stsz.u32()?,
            size => size,
        };
        entries.push(Entry {
            offset: at,
            size,
            duration: durations.next().ok_or_else(damaged)?,
            delay: delays.as_mut().and_then(Iterator::next).unwrap_or(0) as i32,
            is_keyframe: match &mut keyframes {
                Some(numbers) => numbers.next_if_eq(&number).is_some(),
                None => true,
            },
        });
        at = at.checked_add(size.into()).ok_or_else(damaged)?;
        left -= 1;
    }
    Ok(entries)
}

/// What frames of a fragmented file have when their fragment does not say.
fn fragment_defaults(moov: &[u8], id: u32) -> Result<Defaults> {
    let Ok(mvex) = child(moov, b"mvex") else {
        return Ok(Defaults::default());
    };
    for (_, body) in boxes(mvex).filter(|b| &b.0 == b"trex") {
        let mut trex = Fields(body);
        trex.take(4)?;
        if trex.u32()? == id {
            trex.take(4)?;
            return Ok(Defaults { duration: trex.u32()?, size: trex.u32()?, flags: trex.u32()? });
        }
    }
    Ok(Defaults::default())
}

fn read_fragment(moof: &[u8], start: u64, track: &mut Track, trex: Defaults) -> Result<()> {
    let mut data_end = start;
    for (_, traf) in boxes(moof).filter(|b| &b.0 == b"traf") {
        let mut tfhd = Fields(child(traf, b"tfhd")?);
        let flags = tfhd.u32()?;
        let is_ours = tfhd.u32()? == track.id;
        let base = match flags {
            f if f & 1 != 0 => u64::from(tfhd.u32()?) << 32 | u64::from(tfhd.u32()?),
            f if f & 0x20000 != 0 => start,
            _ => data_end,
        };
        if flags & 2 != 0 {
            tfhd.take(4)?;
        }
        let mut optional = |bit, default| match flags & bit {
            0 => Ok(default),
            _ => tfhd.u32(),
        };
        let defaults = Defaults {
            duration: optional(8, trex.duration)?,
            size: optional(0x10, trex.size)?,
            flags: optional(0x20, trex.flags)?,
        };

        let mut at = base;
        for (_, body) in boxes(traf).filter(|b| &b.0 == b"trun") {
            let mut trun = Fields(body);
            let flags = trun.u32()?;
            let count = trun.u32()?;
            if flags & 1 != 0 {
                let offset = trun.u32()? as i32;
                at = base.checked_add_signed(offset.into()).ok_or_else(damaged)?;
            }
            let mut first_flags = match flags & 4 {
                0 => None,
                _ => Some(trun.u32()?),
            };
            // Without a row per frame, nothing else limits how many a damaged file can claim.
            if flags & 0xf00 == 0 && count > 1 << 20 {
                return Err(damaged());
            }
            for _ in 0..count {
                let mut optional = |bit, default| match flags & bit {
                    0 => Ok(default),
                    _ => trun.u32(),
                };
                let duration = optional(0x100, defaults.duration)?;
                let size = optional(0x200, defaults.size)?;
                let frame_flags = optional(0x400, defaults.flags)?;
                let delay = optional(0x800, 0)? as i32;
                let frame_flags = first_flags.take().unwrap_or(frame_flags);
                if is_ours {
                    track.entries.push(Entry {
                        offset: at,
                        size,
                        duration,
                        delay,
                        is_keyframe: frame_flags & 0x10000 == 0,
                    });
                }
                at = at.checked_add(size.into()).ok_or_else(damaged)?;
            }
        }
        data_end = at;
    }
    Ok(())
}

fn damaged() -> String {
    "damaged file: its index does not add up".into()
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

/// Reads numbers off the front of a box.
struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn take(&mut self, size: usize) -> Result<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(size).ok_or_else(damaged)?;
        self.0 = rest;
        Ok(taken)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Result<u32> {
        self.take(4).map(be32)
    }
}

/// The boxes inside a box, stopping at anything that is not one.
fn boxes(mut body: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    std::iter::from_fn(move || {
        let header = body.get(..8)?;
        let size = match be32(header) {
            0 => body.len(),
            size => size as usize,
        };
        let inside = body.get(8..size)?;
        body = &body[size..];
        Some(([header[4], header[5], header[6], header[7]], inside))
    })
}

fn child<'a>(body: &'a [u8], name: &[u8; 4]) -> Result<&'a [u8]> {
    boxes(body).find(|b| &b.0 == name).map(|b| b.1).ok_or_else(|| {
        let name = String::from_utf8_lossy(name);
        format!("damaged file: it has no \"{name}\" box")
    })
}

/// The rows of a table that starts with how many it has.
fn table(body: &[u8], row: usize) -> Result<std::slice::ChunksExact<'_, u8>> {
    let mut fields = Fields(body);
    fields.take(4)?;
    let size = (fields.u32()? as usize).checked_mul(row);
    Ok(fields.take(size.ok_or_else(damaged)?)?.chunks_exact(row))
}

/// Values from a table of (how many times, value).
fn repeated(body: &[u8]) -> Result<impl Iterator<Item = u32> + '_> {
    Ok(table(body, 8)?.flat_map(|row| std::iter::repeat_n(be32(&row[4..]), be32(row) as usize)))
}
