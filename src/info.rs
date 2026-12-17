//! `camkit info`: what a stream is, as the camera says and as measured.

use crate::color;
use crate::json::{object, Json};
use crate::playing::{describe, describe_sound, video_json, Playing, Source};
use crate::problem::Problem;
use crate::stop::say;
use std::time::Duration;
use tokio::time::Instant;

/// Watch for at least this long, and until there are two keyframes to measure between.
const ENOUGH: Duration = Duration::from_secs(3);
const AT_MOST: Duration = Duration::from_secs(12);

pub async fn run(source: &Source, is_json: bool) -> Result<(), Problem> {
    let mut playing = Playing::open(source).await?;
    let started = Instant::now();
    let (mut times, mut bytes, mut keyframes) = (Vec::new(), 0, Vec::new());
    // Measured by the times in the video, as a camera may send the start of it faster.
    loop {
        match playing.frame(started + AT_MOST).await {
            Ok(Some(frame)) => {
                bytes += frame.bytes;
                times.push(frame.time);
                if frame.is_keyframe {
                    keyframes.push(frame.time);
                }
                if keyframes.len() > 1 && started.elapsed() > ENOUGH {
                    break;
                }
            }
            Ok(None) | Err(Problem::Ended) => break,
            Err(problem) if times.is_empty() => return Err(problem),
            Err(_) => break,
        }
    }
    let clock = f64::from(playing.video.clock_rate);
    let has_b_frames = !times.is_sorted();
    let frames = times.len() as f64;
    times.sort_unstable();
    // With B-frames, some at both ends are missing.
    let edge = if has_b_frames && times.len() > 30 { 8 } else { 0 };
    let whole = &times[edge..times.len() - edge];
    let fps = match whole {
        [first, .., last] if last > first => {
            Some((whole.len() - 1) as f64 * clock / (last - first) as f64)
        }
        _ => None,
    };
    let kbps = fps.map(|fps| bytes as f64 * 8.0 / 1000.0 / (frames / fps));
    let seconds = fps.map_or(0.0, |fps| frames / fps);
    let interval = match keyframes[..] {
        [first, .., last] => Some((last - first) as f64 / clock / (keyframes.len() - 1) as f64),
        _ => None,
    };

    let picture = playing.picture();
    let sounds = || playing.tracks.iter().filter(|track| track.kind == "audio");
    if is_json {
        let video = video_json(&playing.video, picture.as_ref())
            .with("fps", fps)
            .with("kbps", kbps)
            .with("keyframe_interval_s", interval)
            .with("b_frames", has_b_frames);
        let audio: Vec<Json> = sounds().map(|track| track.json()).collect();
        let result = object! {
            "ok" => true,
            "url" => source.address.url.as_str(),
            "server" => playing.server(),
            "login" => playing.login_kind(),
            "transport" => source.transport.name(),
            "video" => video,
            "audio" => audio,
        };
        say!("{result}");
    } else {
        let label = |text| color::dim(text);
        say!("{}{}", label("URL        "), color::url(&source.address.url));
        if let Some(server) = playing.server() {
            say!("{}{server}", label("Server     "));
        }
        say!("{}{}", label("Login      "), playing.login_kind().unwrap_or("none"));
        say!("{}{}", label("Video      "), color::bold(describe(&playing.video, picture.as_ref())));
        if let (Some(fps), Some(kbps)) = (fps, kbps) {
            say!("{}{fps:.2} fps, {:.2} Mbit/s", label("Rate       "), kbps / 1000.0);
        }
        match interval {
            Some(seconds) => say!("{}every {seconds:.1} s", label("Keyframes  ")),
            None if keyframes.is_empty() => say!("{}none seen", label("Keyframes  ")),
            None => say!("{}one seen in {seconds:.0} s", label("Keyframes  ")),
        }
        say!("{}{}", label("B-frames   "), if has_b_frames { "yes" } else { "no" });
        let sounds: Vec<String> = sounds().map(describe_sound).collect();
        let sounds = match sounds.is_empty() {
            true => "none".into(),
            false => sounds.join("; "),
        };
        say!("{}{sounds}", label("Audio      "));
    }
    playing.close().await;
    Ok(())
}
