//! Stream descriptions (SDP): what a camera offers.

use crate::auth::from_base64;
use crate::json::{object, Json};

#[derive(Clone, Debug, PartialEq)]
pub struct Track {
    /// `video`, `audio` or `application`.
    pub kind: String,
    /// As in the RTP standards, in capitals: `H264`, `MPEG4-GENERIC`.
    pub encoding: String,
    pub clock_rate: u32,
    pub channels: Option<u32>,
    pub framerate: Option<f64>,
    /// For the SETUP request: a whole URL, or the end of one.
    pub control: String,
    format: Vec<(String, String)>,
}

impl Track {
    /// The name people know it by.
    pub fn codec(&self) -> &str {
        match self.encoding.as_str() {
            "H264" => "H.264",
            "H265" => "H.265",
            "JPEG" => "MJPEG",
            "MPEG4-GENERIC" | "MP4A-LATM" => "AAC",
            "PCMA" => "G.711 A-law",
            "PCMU" => "G.711 u-law",
            "OPUS" => "Opus",
            "MP4V-ES" => "MPEG-4",
            other => other,
        }
    }

    /// Decoder parameters given here, as NAL units. Some cameras send them only in the video.
    pub fn parameters(&self) -> Vec<Vec<u8>> {
        let names = ["sprop-vps", "sprop-sps", "sprop-pps", "sprop-parameter-sets"];
        let values = names.iter().filter_map(|name| self.format.iter().find(|f| f.0 == *name));
        values
            .flat_map(|(_, value)| value.split(','))
            .map(from_base64)
            .filter(|unit| unit.len() > 3)
            .collect()
    }

    pub fn json(&self) -> Json {
        object! {
            "kind" => self.kind.as_str(),
            "codec" => self.codec(),
            "clock_rate" => self.clock_rate,
            "channels" => self.channels,
        }
    }
}

pub fn parse(text: &str) -> Vec<Track> {
    let mut tracks: Vec<Track> = Vec::new();
    for line in text.lines() {
        let Some((kind, value)) = line.trim().split_once('=') else {
            continue;
        };
        if kind == "m" {
            // "video 0 RTP/AVP 96"
            let mut words = value.split_whitespace();
            let kind = words.next().unwrap_or_default().to_string();
            let payload_type = words.nth(2).unwrap_or_default();
            // The old types have fixed numbers, and need no more description.
            let (encoding, clock_rate) = match payload_type {
                "0" => ("PCMU", 8000),
                "8" => ("PCMA", 8000),
                "26" => ("JPEG", 90_000),
                _ => ("unknown", 90_000),
            };
            tracks.push(Track {
                kind,
                encoding: encoding.into(),
                clock_rate,
                channels: None,
                framerate: None,
                control: String::new(),
                format: Vec::new(),
            });
        }
        let (Some(track), "a") = (tracks.last_mut(), kind) else {
            continue;
        };
        let (name, value) = value.split_once(':').unwrap_or((value, ""));
        match name {
            "control" => track.control = value.trim().into(),
            "framerate" => track.framerate = value.trim().parse().ok(),
            "rtpmap" => {
                // "96 H264/90000", with "/2" after it for stereo.
                let mut parts = value.split_whitespace().nth(1).unwrap_or_default().split('/');
                if let Some(name) = parts.next().filter(|name| !name.is_empty()) {
                    track.encoding = name.to_ascii_uppercase();
                }
                if let Some(rate) = parts.next().and_then(|n| n.parse().ok()) {
                    track.clock_rate = std::cmp::max(rate, 1);
                }
                track.channels = parts.next().and_then(|n| n.parse().ok());
            }
            "fmtp" => {
                let (_, fields) = value.trim().split_once(' ').unwrap_or_default();
                for field in fields.split(';') {
                    if let Some((name, value)) = field.split_once('=') {
                        let name = name.trim().to_ascii_lowercase();
                        track.format.push((name, value.trim().into()));
                    }
                }
            }
            _ => {}
        }
    }
    tracks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_camera_with_sound() {
        let tracks = parse(
            "v=0\r\na=control:*\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 h264/90000\r\n\
             a=fmtp:96 packetization-mode=1; sprop-parameter-sets=Z2QAKg==,aO48gA==\r\n\
             a=framerate:25.0\r\na=control:trackID=1\r\n\
             m=audio 0 RTP/AVP 8\r\na=control:trackID=2\r\n\
             m=audio 0 RTP/AVP 97\r\na=rtpmap:97 mpeg4-generic/48000/2\r\n",
        );
        let video = &tracks[0];
        assert_eq!((video.codec(), video.clock_rate), ("H.264", 90_000));
        assert_eq!((video.control.as_str(), video.framerate), ("trackID=1", Some(25.0)));
        assert_eq!(video.parameters(), [[0x67, 0x64, 0, 0x2a], [0x68, 0xee, 0x3c, 0x80]]);
        assert_eq!((tracks[1].codec(), tracks[1].clock_rate), ("G.711 A-law", 8000));
        assert_eq!((tracks[2].codec(), tracks[2].channels), ("AAC", Some(2)));
    }

    #[test]
    fn nonsense_does_not_panic() {
        assert!(parse("").is_empty());
        let tracks =
            parse("m=\r\na=rtpmap:\r\na=rtpmap:96 /0\r\na=fmtp:\r\na=fmtp:96 =;x\r\nm=video");
        assert_eq!(tracks.len(), 2);
    }
}
