//! Picks the reader for a file to serve, by its contents first and its name second, so a video
//! can be served whatever its extension. Every reader returns the same [`Video`].

use super::mp4::Video;
use super::{mkv, raw};
use crate::media::Codec;
use std::path::Path;

type Result<T> = std::result::Result<T, String>;

/// Opens a file as a video to serve, choosing the reader for its format. The magic numbers at the
/// start of a file are checked first, as files are often misnamed; the extension decides the rest,
/// and gives the codec of a raw stream, whose bytes do not say which it is.
pub fn open(path: &Path, fps: f64) -> Result<Video> {
    let head = head(path)?;
    let extension = extension(path);
    let is = |names: &[&str]| extension.as_deref().is_some_and(|e| names.contains(&e));

    if head.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) || is(&["mkv", "webm"]) {
        return mkv::open(path);
    }
    if head.get(4..8) == Some(b"ftyp") || is(&["mp4", "mov", "m4v"]) {
        return super::mp4::open(path);
    }
    let is_annex_b = head.starts_with(&[0, 0, 1]) || head.starts_with(&[0, 0, 0, 1]);
    if is_annex_b || is(&["h264", "264", "avc", "h265", "265", "hevc", "bin", "raw", "nal", "es"]) {
        let hint = match extension.as_deref() {
            Some("h264" | "264" | "avc") => Some(Codec::H264),
            Some("h265" | "265" | "hevc") => Some(Codec::H265),
            _ => None,
        };
        return raw::open(path, hint, fps);
    }
    Err("unknown video format: expected MP4, MOV, or a raw H.264 or H.265 stream".into())
}

/// The first bytes of a file, enough to tell its format.
fn head(path: &Path) -> Result<Vec<u8>> {
    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut head = vec![0; 16];
    let read = read_up_to(&mut file, &mut head).map_err(|e| e.to_string())?;
    head.truncate(read);
    Ok(head)
}

fn read_up_to(file: &mut impl std::io::Read, buffer: &mut [u8]) -> std::io::Result<usize> {
    let mut read = 0;
    while read < buffer.len() {
        match file.read(&mut buffer[read..])? {
            0 => break,
            n => read += n,
        }
    }
    Ok(read)
}

fn extension(path: &Path) -> Option<String> {
    Some(path.extension()?.to_string_lossy().to_ascii_lowercase())
}
