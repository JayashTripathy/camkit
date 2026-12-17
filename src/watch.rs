//! `camkit watch`: measures how stable a stream is, reconnecting when it breaks.

use crate::color;
use crate::json::{object, Json};
use crate::playing::{describe, Playing, Source};
use crate::problem::Problem;
use crate::stop::{self, say};
use std::time::Duration;
use tokio::time::{sleep, Instant};

/// A pause between frames that people notice. Slow cameras send one frame a second.
const STALL: Duration = Duration::from_secs(2);
const MAX_WAIT: Duration = Duration::from_secs(30);

#[derive(Default)]
struct Count {
    frames: u32,
    bytes: usize,
    lost: u64,
    damaged: u32,
    longest_gap: Duration,
}

impl Count {
    fn rates(&self, time: Duration) -> (f64, f64) {
        let seconds = time.as_secs_f64().max(0.001);
        let kbps = self.bytes as f64 * 8.0 / 1000.0 / seconds;
        (f64::from(self.frames) / seconds, kbps)
    }

    fn json(&self, event: &str, at: Duration, time: Duration) -> Json {
        let (fps, kbps) = self.rates(time);
        object! {
            "event" => event,
            "at_s" => at.as_secs_f64(),
            "fps" => fps,
            "kbps" => kbps,
            "frames" => self.frames,
            "lost_packets" => self.lost,
            "damaged_frames" => self.damaged,
            "longest_gap_ms" => self.longest_gap.as_secs_f64() * 1000.0,
        }
    }

    fn add(&mut self, other: &Count) {
        self.frames += other.frames;
        self.bytes += other.bytes;
        self.lost += other.lost;
        self.damaged += other.damaged;
        self.longest_gap = self.longest_gap.max(other.longest_gap);
    }
}

/// False if the camera stopped accepting the login, which was then reported.
pub async fn run(
    source: &Source,
    is_json: bool,
    every: Duration,
    time: Option<Duration>,
) -> Result<bool, Problem> {
    let first = Playing::open(source).await?;
    stop::listen();
    let started = Instant::now();
    let connected = |playing: &Playing| {
        let what = describe(&playing.video, playing.picture().as_ref());
        match is_json {
            true => say!(
                "{}",
                object! {
                    "event" => "connected",
                    "at_s" => started.elapsed().as_secs_f64(),
                    "url" => source.address.url.as_str(),
                    "video" => what,
                }
            ),
            false => say!(
                "{}  {}: {what}",
                color::dim(format!("{:>6.0} s", started.elapsed().as_secs_f32())),
                color::ok("connected")
            ),
        }
    };
    let failed = |event: &str, problem: &Problem| match is_json {
        true => say!(
            "{}",
            object! {
                "event" => event,
                "at_s" => started.elapsed().as_secs_f64(),
                "error" => problem.json(),
            }
        ),
        false => say!(
            "{}  {}: {problem}",
            color::dim(format!("{:>6.0} s", started.elapsed().as_secs_f32())),
            color::bad(event)
        ),
    };
    connected(&first);

    let (mut total, mut now) = (Count::default(), Count::default());
    let (mut stalls, mut disconnects, mut is_locked_out) = (0u32, 0u32, false);
    let (mut lost_before, mut last_frame) = (0, started);
    // Since the last frame before a disconnect, until the first one after it.
    let (mut offline, mut offline_since) = (Duration::ZERO, None);
    let mut playing = Some(first);
    let mut wait = Duration::from_secs(1);
    let mut retry = started;
    let mut line_start = started;
    let end = time.map(|time| started + time);
    // Short steps, to stop soon after being asked to.
    let step = Duration::from_millis(200);
    while !stop::is_requested() && end.is_none_or(|end| Instant::now() < end) {
        let line_end = line_start + every;
        if let Some(open) = &mut playing {
            let until = (Instant::now() + step).min(line_end);
            match open.frame(end.map_or(until, |end| until.min(end))).await {
                Ok(Some(frame)) => {
                    if let Some(since) = offline_since.take() {
                        offline += frame.at - since;
                        last_frame = frame.at;
                    }
                    let gap = frame.at - last_frame;
                    stalls += u32::from(gap > STALL);
                    now.longest_gap = now.longest_gap.max(gap);
                    last_frame = frame.at;
                    now.frames += 1;
                    now.bytes += frame.bytes;
                    now.damaged += u32::from(frame.is_damaged);
                    now.lost += open.receiver.lost - lost_before;
                    lost_before = open.receiver.lost;
                    wait = Duration::from_secs(1);
                }
                Ok(None) => {}
                Err(ended) => {
                    playing = None;
                    if ended == Problem::Ended {
                        break;
                    }
                    failed("disconnected", &ended);
                    disconnects += 1;
                    offline_since.get_or_insert(last_frame);
                    retry = Instant::now() + wait;
                }
            }
        } else if Instant::now() < retry {
            sleep(step).await;
        } else {
            match Playing::open(source).await {
                Ok(open) => {
                    connected(&open);
                    lost_before = 0;
                    playing = Some(open);
                }
                Err(e) => {
                    failed("cannot_connect", &e);
                    // Trying again could lock the account.
                    if matches!(e, Problem::WrongLogin | Problem::LoginNeeded | Problem::Forbidden)
                    {
                        is_locked_out = true;
                        break;
                    }
                }
            }
            // Longer each time, until video comes.
            wait = (wait * 2).min(MAX_WAIT);
            retry = Instant::now() + wait;
        }

        if Instant::now() >= line_end {
            let time = line_start.elapsed();
            if offline_since.is_none() {
                // A pause that is still going on.
                now.longest_gap = now.longest_gap.max(last_frame.elapsed());
            }
            if is_json {
                say!("{}", now.json("sample", started.elapsed(), time));
            } else {
                let (fps, kbps) = now.rates(time);
                let lost = format!("lost {}", now.lost);
                let lost = if now.lost == 0 { color::dim(lost) } else { color::bad(lost) };
                say!(
                    "{}  {fps:>5.1} fps  {:>6.2} Mbit/s  {lost}  {}",
                    color::dim(format!("{:>6.0} s", started.elapsed().as_secs_f32())),
                    kbps / 1000.0,
                    color::dim(format!("longest gap {} ms", now.longest_gap.as_millis())),
                );
            }
            total.add(&now);
            now = Count::default();
            line_start = Instant::now();
        }
    }

    total.add(&now);
    let time = started.elapsed();
    if let Some(since) = offline_since {
        offline += since.elapsed();
    } else {
        // It may have frozen for good.
        let gap = last_frame.elapsed();
        stalls += u32::from(gap > STALL);
        total.longest_gap = total.longest_gap.max(gap);
    }
    let is_stable = total.lost == 0
        && total.damaged == 0
        && stalls == 0
        && disconnects == 0
        && total.frames > 0;
    if is_json {
        let summary = total
            .json("summary", time, time)
            .with("stalls", stalls)
            .with("disconnects", disconnects)
            .with("offline_s", offline.as_secs_f64())
            .with("stable", is_stable);
        say!("{summary}");
    } else {
        let (fps, kbps) = total.rates(time);
        let verdict = match is_stable {
            true => color::bold(color::ok("Stable")),
            false => color::bold(color::bad("Not stable")),
        };
        say!(
            "\n{verdict} in {:.0} s: {} frames, {fps:.1} fps, {:.2} Mbit/s",
            time.as_secs_f32(),
            total.frames,
            kbps / 1000.0,
        );
        say!(
            "{} packets lost, {} damaged frames, {stalls} stalls, {disconnects} disconnects \
             (offline {:.0} s), longest gap {} ms",
            total.lost,
            total.damaged,
            offline.as_secs_f32(),
            total.longest_gap.as_millis(),
        );
    }
    if let Some(playing) = playing {
        playing.close().await;
    }
    Ok(!is_locked_out)
}
