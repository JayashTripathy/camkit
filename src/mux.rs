//! Writes MP4 files in small complete pieces ("fragments").
//!
//! An ordinary MP4 needs an index at the end, so a crash loses the whole file. Here every
//! fragment carries its own index: a file cut off anywhere still plays up to the cut.

use crate::media::{Codec, Frame};
use crate::sps::{self, Picture};

/// Appends a box: its size, its name, then whatever `body` writes.
fn mp4_box(out: &mut Vec<u8>, name: &[u8; 4], body: impl FnOnce(&mut Vec<u8>)) {
    let start = out.len();
    out.extend([0; 4]);
    out.extend(name);
    body(out);
    let size = (out.len() - start) as u32;
    out[start..start + 4].copy_from_slice(&size.to_be_bytes());
}

fn put32(out: &mut Vec<u8>, values: &[u32]) {
    out.extend(values.iter().flat_map(|value| value.to_be_bytes()));
}

const IDENTITY: [u32; 9] = [0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000];

/// Describes the codec: an `avc1` or `hvc1` box.
fn sample_entry(out: &mut Vec<u8>, codec: Codec, picture: &Picture, parameters: &[Vec<u8>]) {
    let of_kind = |kind: u8| {
        let units = parameters.iter().filter(move |unit| codec.kind(unit) == kind);
        units.collect::<Vec<_>>()
    };
    let put_units = |out: &mut Vec<u8>, units: &[&Vec<u8>]| {
        for unit in units {
            out.extend((unit.len() as u16).to_be_bytes());
            out.extend(*unit);
        }
    };
    let name = if codec == Codec::H264 { b"avc1" } else { b"hvc1" };
    mp4_box(out, name, |b| {
        put32(b, &[0, 1, 0, 0, 0, 0]);
        b.extend((picture.width as u16).to_be_bytes());
        b.extend((picture.height as u16).to_be_bytes());
        put32(b, &[0x48_0000, 0x48_0000, 0]);
        b.extend([0, 1]);
        b.extend([0; 32]);
        b.extend([0, 24, 0xff, 0xff]);
        let depths = [
            0xfc | picture.chroma as u8,
            0xf8 | (picture.bit_depth - 8) as u8,
            0xf8 | (picture.chroma_bit_depth - 8) as u8,
        ];
        if codec == Codec::H264 {
            mp4_box(b, b"avcC", |b| {
                let (sps, pps) = (of_kind(7), of_kind(8));
                b.push(1);
                b.extend(&sps[0][1..4]);
                b.extend([0xff, 0xe0 | sps.len() as u8]);
                put_units(b, &sps);
                b.push(pps.len() as u8);
                put_units(b, &pps);
                if !matches!(sps[0][1], 66 | 77 | 88) {
                    b.extend(depths);
                    b.push(0);
                }
            });
        } else {
            mp4_box(b, b"hvcC", |b| {
                // The profile and level are copied from the SPS.
                let sps = sps::unescape(of_kind(33)[0]);
                b.push(1);
                b.extend(&sps[3..15]);
                b.extend([0xf0, 0, 0xfc]);
                b.extend(depths);
                let sub_layers = (sps[2] >> 1 & 7) + 1;
                b.extend([0, 0, sub_layers << 3 | (sps[2] & 1) << 2 | 3]);
                b.push(3);
                for kind in [32, 33, 34] {
                    let units = of_kind(kind);
                    b.extend([0x80 | kind, 0, units.len() as u8]);
                    put_units(b, &units);
                }
            });
        }
    });
}

/// The start of a file, or `None` if the camera's parameters are incomplete or damaged.
pub fn header(codec: Codec, parameters: &[Vec<u8>], clock_rate: u32) -> Option<Vec<u8>> {
    let mut kinds = codec.parameter_kinds().iter();
    if !kinds.all(|kind| parameters.iter().any(|unit| codec.kind(unit) == *kind)) {
        return None;
    }
    let mut units = parameters.iter();
    let sps = units.find(|unit| codec.kind(unit) == codec.sps_kind())?;
    let picture = sps::parse(codec, sps)?;
    if picture.bit_depth > 15 || picture.chroma_bit_depth > 15 {
        return None;
    }

    let mut out = Vec::with_capacity(1024);
    mp4_box(&mut out, b"ftyp", |b| b.extend(b"iso5\0\0\x02\0iso5iso6mp41"));
    mp4_box(&mut out, b"moov", |b| {
        mp4_box(b, b"mvhd", |b| {
            put32(b, &[0, 0, 0, clock_rate, 0, 0x10000, 0x0100_0000, 0, 0]);
            put32(b, &IDENTITY);
            put32(b, &[0, 0, 0, 0, 0, 0, 2]);
        });
        mp4_box(b, b"trak", |b| {
            mp4_box(b, b"tkhd", |b| {
                put32(b, &[3, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
                put32(b, &IDENTITY);
                put32(b, &[picture.width << 16, picture.height << 16]);
            });
            mp4_box(b, b"mdia", |b| {
                mp4_box(b, b"mdhd", |b| put32(b, &[0, 0, 0, clock_rate, 0, 0x55c4_0000]));
                mp4_box(b, b"hdlr", |b| {
                    put32(b, &[0, 0]);
                    b.extend(b"vide\0\0\0\0\0\0\0\0\0\0\0\0video\0");
                });
                mp4_box(b, b"minf", |b| {
                    mp4_box(b, b"vmhd", |b| put32(b, &[1, 0, 0]));
                    mp4_box(b, b"dinf", |b| {
                        mp4_box(b, b"dref", |b| {
                            put32(b, &[0, 1]);
                            mp4_box(b, b"url ", |b| put32(b, &[1]));
                        });
                    });
                    mp4_box(b, b"stbl", |b| {
                        mp4_box(b, b"stsd", |b| {
                            put32(b, &[0, 1]);
                            sample_entry(b, codec, &picture, parameters);
                        });
                        mp4_box(b, b"stts", |b| put32(b, &[0, 0]));
                        mp4_box(b, b"stsc", |b| put32(b, &[0, 0]));
                        mp4_box(b, b"stsz", |b| put32(b, &[0, 0, 0]));
                        mp4_box(b, b"stco", |b| put32(b, &[0, 0]));
                    });
                });
            });
        });
        mp4_box(b, b"mvex", |b| mp4_box(b, b"trex", |b| put32(b, &[0, 1, 1, 0, 0, 0])));
    });
    Some(out)
}

/// One fragment. Frames come in decoding order, with times from the start of the file; `end` is
/// when the last one stops showing.
///
/// MP4 wants a decoding time for each frame, which cameras do not send. The display times in
/// sorted order serve as decoding times, and the difference is stored with each frame.
pub fn fragment(number: u32, frames: &[Frame], end: i64) -> Vec<u8> {
    let mut times: Vec<i64> = frames.iter().map(|frame| frame.time).collect();
    times.sort_unstable();
    let first = times.first().copied().unwrap_or(0).max(0);
    times.push(end);
    let size = |frame: &Frame| frame.units.iter().map(|unit| unit.len() + 4).sum::<usize>();

    let data: usize = frames.iter().map(size).sum();
    let mut out = Vec::with_capacity(data + frames.len() * 16 + 128);
    let mut offset_at = 0;
    mp4_box(&mut out, b"moof", |b| {
        mp4_box(b, b"mfhd", |b| put32(b, &[0, number]));
        mp4_box(b, b"traf", |b| {
            // Offsets count from the start of this fragment.
            mp4_box(b, b"tfhd", |b| put32(b, &[0x02_0000, 1]));
            mp4_box(b, b"tfdt", |b| {
                put32(b, &[0x0100_0000, (first >> 32) as u32, first as u32]);
            });
            mp4_box(b, b"trun", |b| {
                // Each frame has a duration, size, flags and signed display offset.
                put32(b, &[0x0100_0f01, frames.len() as u32]);
                offset_at = b.len();
                put32(b, &[0]);
                for (i, frame) in frames.iter().enumerate() {
                    let duration = (times[i + 1] - times[i]).max(0) as u32;
                    let flags = match frame.is_keyframe {
                        true => 0x0200_0000,
                        false => 0x0101_0000,
                    };
                    let shown_later = (frame.time - times[i]) as i32 as u32;
                    put32(b, &[duration, size(frame) as u32, flags, shown_later]);
                }
            });
        });
    });
    let data_start = (out.len() + 8) as u32;
    out[offset_at..offset_at + 4].copy_from_slice(&data_start.to_be_bytes());
    mp4_box(&mut out, b"mdat", |b| {
        for unit in frames.iter().flat_map(|frame| &frame.units) {
            put32(b, &[unit.len() as u32]);
            b.extend(unit);
        }
    });
    out
}
