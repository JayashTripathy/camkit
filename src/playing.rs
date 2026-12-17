//! Watching a camera: everything from connecting to getting video frames.

use crate::address::Address;
use crate::client::{Client, Transport};
use crate::json::{object, Json};
use crate::media::{Codec, Frame, Receiver};
use crate::problem::Problem;
use crate::sdp::Track;
use crate::sps::{self, Picture};
use std::time::Duration;
use tokio::time::Instant;

/// How to watch a camera.
#[derive(Clone)]
pub struct Source {
    pub address: Address,
    pub transport: Transport,
    /// How long to wait for an answer or for video.
    pub limit: Duration,
}

pub struct Playing {
    client: Client,
    transport: Transport,
    limit: Duration,
    /// Everything the camera offers, with sound.
    pub tracks: Vec<Track>,
    pub video: Track,
    pub receiver: Receiver,
    /// When we asked for video.
    started: Instant,
    last_packet: Option<Instant>,
    /// Why no more packets come.
    over: Option<Problem>,
}

impl Playing {
    pub async fn open(source: &Source) -> Result<Self, Problem> {
        let mut client = Client::connect(&source.address, source.limit).await?;
        client.options().await?;
        let tracks = client.describe().await?;
        Self::start(client, tracks, source).await
    }

    pub async fn start(
        mut client: Client,
        tracks: Vec<Track>,
        source: &Source,
    ) -> Result<Self, Problem> {
        let mut videos = tracks.iter().filter(|track| track.kind == "video");
        let video = videos.next().ok_or(Problem::NoVideo)?.clone();
        client.setup(&video, source.transport).await?;
        let started = Instant::now();
        client.play().await?;
        Ok(Self {
            client,
            transport: source.transport,
            limit: source.limit,
            receiver: Receiver::new(&video),
            tracks,
            video,
            started,
            last_packet: None,
            over: None,
        })
    }

    /// The next frame, or `None` at `end`. It is an error if nothing comes for too long.
    pub async fn frame(&mut self, end: Instant) -> Result<Option<Frame>, Problem> {
        loop {
            if let Some(frame) = self.receiver.next() {
                return Ok(Some(frame));
            }
            if let Some(problem) = &self.over {
                return Err(problem.clone());
            }
            let silent = self.last_packet.unwrap_or(self.started) + self.limit;
            match self.client.packet(end.min(silent)).await {
                Ok(Some((packet, at))) => {
                    self.last_packet = Some(at);
                    self.receiver.push(&packet, at);
                }
                Ok(None) if end <= Instant::now() => return Ok(None),
                Ok(None) => return Err(Problem::NoData(self.transport.name())),
                Err(problem) => {
                    // The last frame may be whole.
                    self.receiver.finish();
                    self.over = Some(problem);
                }
            }
        }
    }

    /// Waits for a whole keyframe, which is when a player can show something. Says how long it
    /// took from asking for video.
    pub async fn first_picture(&mut self) -> Result<Duration, Problem> {
        let end = self.started + self.limit;
        while let Some(frame) = self.frame(end).await? {
            if frame.is_keyframe && !frame.is_damaged {
                return Ok(frame.at - self.started);
            }
        }
        Err(match self.last_packet {
            Some(_) => Problem::NoKeyframe,
            None => Problem::NoData(self.transport.name()),
        })
    }

    pub fn picture(&self) -> Option<Picture> {
        picture(&self.receiver)
    }

    pub fn server(&self) -> Option<&str> {
        self.client.server.as_deref()
    }

    pub fn login_kind(&self) -> Option<&'static str> {
        self.client.login_kind()
    }

    pub async fn close(self) {
        self.client.close().await;
    }
}

fn picture(receiver: &Receiver) -> Option<Picture> {
    let codec = receiver.codec();
    let mut units = receiver.parameters.iter();
    let sps = units.find(|unit| codec != Codec::Other && codec.kind(unit) == codec.sps_kind())?;
    sps::parse(codec, sps)
}

/// "H.264 High, level 4.1, 1920x1080"
pub fn describe(video: &Track, picture: Option<&Picture>) -> String {
    let mut text = video.codec().to_string();
    if let Some(p) = picture {
        text += &format!(" {}, level {}, {}x{}", p.profile, p.level, p.width, p.height);
    }
    text
}

pub fn video_json(video: &Track, picture: Option<&Picture>) -> Json {
    object! {
        "codec" => video.codec(),
        "profile" => picture.map(|p| p.profile.as_str()),
        "level" => picture.map(|p| p.level.as_str()),
        "width" => picture.map(|p| p.width),
        "height" => picture.map(|p| p.height),
        "bit_depth" => picture.map(|p| p.bit_depth),
    }
}

/// "AAC, 48000 Hz, 2 channels"
pub fn describe_sound(track: &Track) -> String {
    let mut text = format!("{}, {} Hz", track.codec(), track.clock_rate);
    if let Some(channels) = track.channels {
        text += &format!(", {channels} channel{}", if channels == 1 { "" } else { "s" });
    }
    text
}
