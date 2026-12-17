//! A built-in test pattern, so `serve` can be a camera with no file on disk. It paints SMPTE-style
//! colour bars with a sweeping bar and a frame counter, then wraps each frame as H.264.
//!
//! There is no real encoder here, in keeping with the rest of the tool: every macroblock is coded
//! as `I_PCM`, which carries its raw samples, so the "encoding" is only wrapping YUV in valid
//! H.264 slice syntax. Frames are therefore uncompressed and large — fine for a local test source,
//! not for density. Every frame is its own keyframe. The frames are muxed into a short fragmented
//! MP4 ([`mp4`]), which `serve` loops like any other clip.

use crate::media::{Codec, Frame};
use crate::mux;
use tokio::time::Instant;

/// What to generate. Width and height are whole macroblocks (multiples of 16).
pub struct Spec {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Length of the loop; the sweep returns to the start so it joins seamlessly.
    pub seconds: f64,
}

impl Default for Spec {
    fn default() -> Self {
        Spec { width: 640, height: 480, fps: 25, seconds: 3.0 }
    }
}

impl Spec {
    /// Parses `WIDTHxHEIGHT@FPS`, any part optional: ``, `1280x720`, `@30`, `1280x720@30`.
    pub fn parse(spec: &str) -> Result<Spec, String> {
        let mut out = Spec::default();
        let spec = spec.trim();
        if spec.is_empty() {
            return Ok(out);
        }
        let (size, fps) = spec.split_once('@').unwrap_or((spec, ""));
        if !size.is_empty() {
            let (w, h) = size.split_once(['x', 'X']).ok_or("size must look like 1280x720")?;
            let round = |value: &str, what: &str, lo: u32, hi: u32| -> Result<u32, String> {
                let n: u32 = value.trim().parse().map_err(|_| format!("{what} is not a number"))?;
                let n = n / 16 * 16; // Whole macroblocks.
                if n < lo || n > hi {
                    return Err(format!("{what} must be {lo}..={hi}"));
                }
                Ok(n)
            };
            out.width = round(w, "width", 160, 3840)?;
            out.height = round(h, "height", 112, 2160)?;
        }
        if !fps.is_empty() {
            out.fps = fps.trim().parse().map_err(|_| "fps is not a number".to_string())?;
            if out.fps < 1 || out.fps > 120 {
                return Err("fps must be 1..=120".into());
            }
        }
        Ok(out)
    }

    /// A short, human name for logs and ONVIF.
    pub fn name(&self) -> String {
        format!("testsrc {}x{}@{}", self.width, self.height, self.fps)
    }
}

/// A complete, self-contained fragmented MP4 of the test pattern, labelled so one stream can be
/// told from another at a glance (the label is drawn large, top-left).
pub fn mp4(spec: &Spec, label: &str) -> Vec<u8> {
    let timescale = 90_000u32;
    let per_frame = (f64::from(timescale) / f64::from(spec.fps)).round().max(1.0) as i64;
    let count = (spec.seconds * f64::from(spec.fps)).round().max(1.0) as u32;

    let parameters = vec![sps(spec), pps()];
    let frames: Vec<Frame> = (0..count)
        .map(|i| {
            let (y, u, v) = paint(spec, i, count, label);
            Frame {
                units: vec![slice(spec, &y, &u, &v, i)],
                time: i64::from(i) * per_frame,
                is_keyframe: true,
                is_damaged: false,
                bytes: 0,
                at: Instant::now(),
            }
        })
        .collect();

    // `header` parses our SPS the same way a real one is read; the unwrap holds as long as the SPS
    // above stays valid, which the round-trip test checks.
    let mut out =
        mux::header(Codec::H264, &parameters, timescale).expect("generated SPS/PPS must be valid");
    out.extend(mux::fragment(1, &frames, i64::from(count) * per_frame));
    out
}

// ---- the picture ------------------------------------------------------------------------------

/// Paints one frame as separate Y, U and V planes (4:2:0, full range BT.601).
fn paint(spec: &Spec, frame: u32, count: u32, label: &str) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let (w, h) = (spec.width as usize, spec.height as usize);
    let bars_height = h * 3 / 4;
    // A big label in a dark box, top-left, naming this stream.
    let big = (w / 320).max(2) + 2;
    let label_w = (big * 2 + label.chars().count() * 6 * big).min(w);
    let label_h = (big * 9).min(bars_height);
    // 75% SMPTE-style bars.
    let bars = [
        (180, 180, 180),
        (180, 180, 0),
        (0, 180, 180),
        (0, 180, 0),
        (180, 0, 180),
        (180, 0, 0),
        (0, 0, 180),
    ];
    let strip = (40, 40, 40); // Neutral, so white text stays white.
    let sweep_x = (frame as usize * w) / count.max(1) as usize;

    let colour = |x: usize, y: usize| -> (u8, u8, u8) {
        if y >= bars_height || (x < label_w && y < label_h) {
            strip // The info strip and the label box share one neutral background.
        } else if x >= sweep_x.saturating_sub(3) && x < sweep_x + 4 {
            (235, 235, 235) // The sweeping bar.
        } else {
            let bar = (x * bars.len() / w).min(bars.len() - 1);
            let (r, g, b) = bars[bar];
            (r, g, b)
        }
    };

    let mut yp = vec![0u8; w * h];
    let mut up = vec![128u8; (w / 2) * (h / 2)];
    let mut vp = vec![128u8; (w / 2) * (h / 2)];
    for y in 0..h {
        for x in 0..w {
            yp[y * w + x] = rgb_to_yuv(colour(x, y)).0;
        }
    }
    for cy in 0..h / 2 {
        for cx in 0..w / 2 {
            let (_, u, v) = rgb_to_yuv(colour(cx * 2, cy * 2));
            up[cy * (w / 2) + cx] = u;
            vp[cy * (w / 2) + cx] = v;
        }
    }

    // Two lines of white text in the strip, luma only (the strip's chroma is already neutral).
    let line1 = "RTSP-TOOLS TESTSRC".to_string();
    let secs = f64::from(frame) / f64::from(spec.fps);
    let line2 =
        format!("{}X{} {}FPS  FRAME {}  T={:.1}", spec.width, spec.height, spec.fps, frame, secs);
    let scale = (w / 320).max(2);
    let base = bars_height + scale * 2;
    text(&mut yp, w, h, scale, scale, base, &line1);
    text(&mut yp, w, h, scale, scale, base + scale * 9, &line2);
    // The big per-stream label, in its box.
    text(&mut yp, w, h, big, big, big, label);

    (yp, up, vp)
}

fn rgb_to_yuv((r, g, b): (u8, u8, u8)) -> (u8, u8, u8) {
    let (r, g, b) = (i32::from(r), i32::from(g), i32::from(b));
    let clamp = |n: i32| n.clamp(0, 255) as u8;
    let y = (299 * r + 587 * g + 114 * b + 500) / 1000;
    let u = (-169 * r - 331 * g + 500 * b + 500) / 1000 + 128;
    let v = (500 * r - 419 * g - 81 * b + 500) / 1000 + 128;
    (clamp(y), clamp(u), clamp(v))
}

/// Draws a string into the luma plane at `scale`, white on whatever is there.
fn text(yp: &mut [u8], w: usize, h: usize, sx: usize, sy: usize, top: usize, s: &str) {
    let mut x0 = sx * 2;
    for ch in s.chars() {
        let glyph = glyph(ch);
        for (row, bits) in glyph.iter().enumerate() {
            for col in 0..5 {
                if bits >> (4 - col) & 1 == 1 {
                    for dy in 0..sy {
                        for dx in 0..sx {
                            let (px, py) = (x0 + col * sx + dx, top + row * sy + dy);
                            if px < w && py < h {
                                yp[py * w + px] = 235;
                            }
                        }
                    }
                }
            }
        }
        x0 += 6 * sx;
    }
}

/// A 5x7 bitmap for the characters the two lines use; a box for anything else.
fn glyph(ch: char) -> [u8; 7] {
    match ch {
        ' ' => [0, 0, 0, 0, 0, 0, 0],
        '.' => [0, 0, 0, 0, 0, 0x0c, 0x0c],
        '-' => [0, 0, 0, 0x1f, 0, 0, 0],
        '=' => [0, 0, 0x1f, 0, 0x1f, 0, 0],
        '0' => [0x0e, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0e],
        '1' => [0x04, 0x0c, 0x04, 0x04, 0x04, 0x04, 0x0e],
        '2' => [0x0e, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1f],
        '3' => [0x1f, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0e],
        '4' => [0x02, 0x06, 0x0a, 0x12, 0x1f, 0x02, 0x02],
        '5' => [0x1f, 0x10, 0x1e, 0x01, 0x01, 0x11, 0x0e],
        '6' => [0x06, 0x08, 0x10, 0x1e, 0x11, 0x11, 0x0e],
        '7' => [0x1f, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0e, 0x11, 0x11, 0x0e, 0x11, 0x11, 0x0e],
        '9' => [0x0e, 0x11, 0x11, 0x0f, 0x01, 0x02, 0x0c],
        'A' => [0x0e, 0x11, 0x11, 0x1f, 0x11, 0x11, 0x11],
        'B' => [0x1e, 0x11, 0x11, 0x1e, 0x11, 0x11, 0x1e],
        'C' => [0x0e, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0e],
        'D' => [0x1c, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1c],
        'E' => [0x1f, 0x10, 0x10, 0x1e, 0x10, 0x10, 0x1f],
        'F' => [0x1f, 0x10, 0x10, 0x1e, 0x10, 0x10, 0x10],
        'G' => [0x0e, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0f],
        'H' => [0x11, 0x11, 0x11, 0x1f, 0x11, 0x11, 0x11],
        'I' => [0x0e, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0e],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0c],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1f],
        'M' => [0x11, 0x1b, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x11, 0x19, 0x15, 0x13, 0x11, 0x11],
        'O' => [0x0e, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0e],
        'P' => [0x1e, 0x11, 0x11, 0x1e, 0x10, 0x10, 0x10],
        'Q' => [0x0e, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0d],
        'R' => [0x1e, 0x11, 0x11, 0x1e, 0x14, 0x12, 0x11],
        'S' => [0x0f, 0x10, 0x10, 0x0e, 0x01, 0x01, 0x1e],
        'T' => [0x1f, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0e],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0a, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1b, 0x11],
        'X' => [0x11, 0x11, 0x0a, 0x04, 0x0a, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0a, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1f, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1f],
        _ => [0x1f, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1f],
    }
}

// ---- the H.264 bitstream ----------------------------------------------------------------------

/// The SPS NAL unit: constrained-baseline, progressive, no cropping (so sizes are whole
/// macroblocks), `pic_order_cnt_type` 2 so slice headers carry no picture-order count.
fn sps(spec: &Spec) -> Vec<u8> {
    let mut w = Writer::new(0x67); // nal_ref_idc 3, type 7.
    w.byte(66); // profile_idc: Baseline.
    w.byte(0); // constraint flags.
    w.byte(40); // level_idc: 4.0.
    w.ue(0); // seq_parameter_set_id
    w.ue(0); // log2_max_frame_num_minus4
    w.ue(2); // pic_order_cnt_type
    w.ue(0); // max_num_ref_frames
    w.bit(0); // gaps_in_frame_num_value_allowed_flag
    w.ue(spec.width / 16 - 1); // pic_width_in_mbs_minus1
    w.ue(spec.height / 16 - 1); // pic_height_in_map_units_minus1
    w.bit(1); // frame_mbs_only_flag
    w.bit(1); // direct_8x8_inference_flag
    w.bit(0); // frame_cropping_flag
    w.bit(0); // vui_parameters_present_flag
    w.finish()
}

/// The PPS NAL unit: CAVLC, one slice group, QP 26.
fn pps() -> Vec<u8> {
    let mut w = Writer::new(0x68); // nal_ref_idc 3, type 8.
    w.ue(0); // pic_parameter_set_id
    w.ue(0); // seq_parameter_set_id
    w.bit(0); // entropy_coding_mode_flag (CAVLC)
    w.bit(0); // bottom_field_pic_order_in_frame_present_flag
    w.ue(0); // num_slice_groups_minus1
    w.ue(0); // num_ref_idx_l0_default_active_minus1
    w.ue(0); // num_ref_idx_l1_default_active_minus1
    w.bit(0); // weighted_pred_flag
    w.bits(0, 2); // weighted_bipred_idc
    w.se(0); // pic_init_qp_minus26
    w.se(0); // pic_init_qs_minus26
    w.se(0); // chroma_qp_index_offset
    w.bit(0); // deblocking_filter_control_present_flag
    w.bit(0); // constrained_intra_pred_flag
    w.bit(0); // redundant_pic_cnt_present_flag
    w.finish()
}

/// One IDR slice: every macroblock is `I_PCM`, carrying its raw 4:2:0 samples.
fn slice(spec: &Spec, yp: &[u8], up: &[u8], vp: &[u8], frame: u32) -> Vec<u8> {
    let (w, h) = (spec.width as usize, spec.height as usize);
    let (cw, mbs_x, mbs_y) = (w / 2, w / 16, h / 16);
    let mut out = Writer::new(0x65); // nal_ref_idc 3, type 5 (IDR).
    out.ue(0); // first_mb_in_slice
    out.ue(7); // slice_type: I (all slices)
    out.ue(0); // pic_parameter_set_id
    out.bits(0, 4); // frame_num (log2_max_frame_num = 4)
    out.ue(frame % 16); // idr_pic_id, varied between pictures
    out.bit(0); // no_output_of_prior_pics_flag
    out.bit(0); // long_term_reference_flag
    out.se(0); // slice_qp_delta

    for my in 0..mbs_y {
        for mx in 0..mbs_x {
            out.ue(25); // mb_type: I_PCM
            out.align(); // pcm_alignment_zero_bits
            for row in 0..16 {
                let start = (my * 16 + row) * w + mx * 16;
                out.raw(&yp[start..start + 16]);
            }
            for plane in [up, vp] {
                for row in 0..8 {
                    let start = (my * 8 + row) * cw + mx * 8;
                    out.raw(&plane[start..start + 8]);
                }
            }
        }
    }
    out.finish()
}

/// Writes an H.264 NAL unit: bits into an RBSP, then the stop bit, then emulation-prevention, with
/// the header byte in front.
struct Writer {
    header: u8,
    rbsp: Vec<u8>,
    partial: u8,
    bits: u8,
}

impl Writer {
    fn new(header: u8) -> Self {
        Writer { header, rbsp: Vec::new(), partial: 0, bits: 0 }
    }

    fn bit(&mut self, value: u32) {
        self.partial = self.partial << 1 | (value & 1) as u8;
        self.bits += 1;
        if self.bits == 8 {
            self.rbsp.push(self.partial);
            (self.partial, self.bits) = (0, 0);
        }
    }

    fn bits(&mut self, value: u32, count: u32) {
        for i in (0..count).rev() {
            self.bit(value >> i);
        }
    }

    /// Exp-Golomb unsigned.
    fn ue(&mut self, value: u32) {
        let n = value + 1;
        let width = 32 - n.leading_zeros();
        for _ in 0..width - 1 {
            self.bit(0);
        }
        self.bits(n, width);
    }

    /// Exp-Golomb signed.
    fn se(&mut self, value: i32) {
        let mapped = if value <= 0 { (-value as u32) * 2 } else { value as u32 * 2 - 1 };
        self.ue(mapped);
    }

    /// Pads with zero bits to the next byte boundary.
    fn align(&mut self) {
        while self.bits != 0 {
            self.bit(0);
        }
    }

    /// Appends one aligned byte (the RBSP starts with a few, before any bit fields).
    fn byte(&mut self, value: u8) {
        debug_assert_eq!(self.bits, 0);
        self.rbsp.push(value);
    }

    /// Appends raw bytes; only valid when byte-aligned (as after `align`).
    fn raw(&mut self, bytes: &[u8]) {
        debug_assert_eq!(self.bits, 0);
        self.rbsp.extend_from_slice(bytes);
    }

    /// Adds the stop bit and returns the whole NAL unit, emulation-prevented.
    fn finish(mut self) -> Vec<u8> {
        self.bit(1); // rbsp_stop_one_bit
        self.align();
        let mut out = vec![self.header];
        let mut zeros = 0;
        for &byte in &self.rbsp {
            if zeros >= 2 && byte <= 3 {
                out.push(3); // emulation_prevention_three_byte
                zeros = 0;
            }
            zeros = if byte == 0 { zeros + 1 } else { 0 };
            out.push(byte);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::serve::mp4;
    use crate::sps;

    #[test]
    fn spec_parses_and_rounds_to_macroblocks() {
        assert!(matches!(Spec::parse(""), Ok(s) if (s.width, s.height, s.fps) == (640, 480, 25)));
        let s = Spec::parse("1280x720@30").unwrap();
        assert_eq!((s.width, s.height, s.fps), (1280, 720, 30));
        // 700 is not a whole macroblock; it rounds down to 688.
        assert_eq!(Spec::parse("700x480").unwrap().width, 688);
        assert!(Spec::parse("100x100").is_err()); // Below the minimum.
        assert!(Spec::parse("640x480@0").is_err());
    }

    #[test]
    fn round_trips_through_the_mp4_reader() {
        // The generator must produce a file our own MP4 reader and SPS parser accept, with the
        // right size, every frame a keyframe.
        let spec = Spec { width: 320, height: 176, fps: 10, seconds: 0.5 };
        let bytes = mp4(&spec, "LIVE1");
        let video = mp4::read_bytes(&bytes).expect("reads back");
        assert_eq!(video.codec, Codec::H264);
        assert_eq!(video.frames.len(), 5);
        assert!(video.frames.iter().all(|f| f.is_keyframe));
        let picture = sps::parse(video.codec, &video.parameters[0]).unwrap();
        assert_eq!((picture.width, picture.height), (320, 176));
    }
}
