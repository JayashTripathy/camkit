//! `camkit record`: saves a stream to an MP4 file, as the camera sent it.

use crate::color;
use crate::json::object;
use crate::media::{Codec, Frame};
use crate::mux;
use crate::playing::{describe, Playing, Source};
use crate::problem::Problem;
use crate::stop::{self, say};
use std::fs::{File, OpenOptions};
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::time::Duration;
use tokio::time::Instant;

/// A keyframe starts a new piece of the file only when this many frames follow it: B-frames that
/// are shown before a keyframe come after it.
const SETTLED: usize = 16;

/// False if it stopped early, which was then reported together with what was saved.
pub async fn run(
    source: &Source,
    path: &Path,
    time: Option<Duration>,
    may_overwrite: bool,
    is_json: bool,
) -> Result<bool, Problem> {
    let name = path.display();
    if path.exists() && !may_overwrite {
        return Err(Problem::File(format!("{name} exists already; use --force to replace it")));
    }
    let mut playing = Playing::open(source).await?;
    let codec = playing.receiver.codec();
    if codec == Codec::Other {
        let codec = playing.video.codec();
        return Err(Problem::Unsupported(format!("recording {codec} video")));
    }
    stop::listen();
    let mut writer = None;
    let reason = receive(&mut playing, path, time, &mut writer).await;
    if std::io::stderr().is_terminal() {
        eprintln!();
    }
    let lost = playing.receiver.lost;
    let video = describe(&playing.video, playing.picture().as_ref());
    let Some(writer) = writer else {
        playing.close().await;
        return Err(reason.err().unwrap_or(Problem::NoKeyframe));
    };
    let saved = writer.finish();
    playing.close().await;
    let saved = saved.map_err(|e| Problem::File(format!("cannot write {name}: {e}")))?;

    let problem = reason.as_ref().err();
    if is_json {
        let result = object! {
            "ok" => problem.is_none(),
            "file" => name.to_string(),
            "video" => video,
            "seconds" => saved.seconds,
            "frames" => saved.frames,
            "bytes" => saved.bytes,
            "lost_packets" => lost,
            "damaged_frames" => saved.damaged,
            "ended_by" => reason.as_ref().copied().unwrap_or("error"),
            "error" => problem.map(Problem::json),
        };
        say!("{result}");
    } else {
        say!(
            "{}: {video}, {:.1} s, {} frames, {:.1} MB",
            color::bold(&name),
            saved.seconds,
            saved.frames,
            saved.bytes as f64 / 1e6
        );
        if saved.damaged > 0 {
            say!(
                "{}",
                color::warn(format!(
                    "{} frames are damaged, as {lost} packets were lost.",
                    saved.damaged
                ))
            );
        }
        if let Some(problem) = problem {
            eprintln!("{}", color::bad(format!("stopped early: {problem}")).on_stderr());
        }
    }
    Ok(problem.is_none())
}

/// Records until done, and says why it is.
async fn receive(
    playing: &mut Playing,
    path: &Path,
    time: Option<Duration>,
    writer: &mut Option<Writer>,
) -> Result<&'static str, Problem> {
    let codec = playing.receiver.codec();
    let clock = playing.video.clock_rate;
    let cannot_write =
        |e: std::io::Error| Problem::File(format!("cannot write {}: {e}", path.display()));
    let started = Instant::now();
    let mut shown = started;
    let shows_progress = std::io::stderr().is_terminal();
    let mut format = Vec::new();
    while !stop::is_requested() {
        let frame = match playing.frame(Instant::now() + Duration::from_millis(200)).await {
            Ok(Some(frame)) => frame,
            Ok(None) if writer.is_none() && started.elapsed() > Duration::from_secs(60) => {
                return Err(Problem::NoKeyframe);
            }
            Ok(None) => continue,
            Err(Problem::Ended) => return Ok("stream_ended"),
            Err(problem) => return Err(problem),
        };
        let parameters = &playing.receiver.parameters;
        let writer = match writer {
            Some(writer) => writer,
            // Nothing can be shown before the first whole keyframe.
            None if !frame.is_keyframe || frame.is_damaged => continue,
            None => {
                let Some(header) = mux::header(codec, parameters, clock) else {
                    continue;
                };
                format = parameters.clone();
                let mut file = OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(path)
                    .map_err(cannot_write)?;
                file.write_all(&header).map_err(cannot_write)?;
                writer.insert(Writer {
                    file,
                    clock: f64::from(clock),
                    start: frame.time,
                    waiting: Vec::new(),
                    saved: Saved { seconds: 0.0, frames: 0, bytes: header.len(), damaged: 0 },
                    pieces: 0,
                })
            }
        };
        if frame.is_keyframe && !frame.is_damaged && *parameters != format {
            return Err(Problem::FormatChanged);
        }
        let length =
            Duration::from_secs_f64((frame.time - writer.start).max(0) as f64 / writer.clock);
        if time.is_some_and(|time| length >= time) {
            return Ok("time");
        }
        writer.add(frame, codec).map_err(cannot_write)?;
        if shows_progress && shown.elapsed() > Duration::from_secs(1) {
            shown = Instant::now();
            eprint!(
                "\r{} ",
                color::dim(format!("recorded {:.0} s; Ctrl-C to stop", length.as_secs_f32()))
                    .on_stderr()
            );
        }
    }
    Ok("stopped")
}

struct Writer {
    file: File,
    clock: f64,
    start: i64,
    /// Frames not yet in the file.
    waiting: Vec<Frame>,
    saved: Saved,
    pieces: u32,
}

struct Saved {
    seconds: f64,
    frames: usize,
    bytes: usize,
    damaged: usize,
}

impl Writer {
    fn add(&mut self, mut frame: Frame, codec: Codec) -> std::io::Result<()> {
        frame.time -= self.start;
        // These are shown before the first keyframe, and need the ones before it.
        if frame.time < 0 {
            return Ok(());
        }
        // The parameters are at the start of the file.
        let kinds = codec.parameter_kinds();
        frame.units.retain(|unit| !kinds.contains(&codec.kind(unit)));
        self.waiting.push(frame);
        let settled = self.waiting.len().saturating_sub(SETTLED);
        let keyframe = (1..settled).rev().find(|i| self.waiting[*i].is_keyframe);
        match keyframe {
            // Not too many small pieces, in case every frame is a keyframe.
            Some(i) if (self.waiting[i].time - self.waiting[0].time) as f64 >= self.clock => {
                self.write(i)
            }
            _ => Ok(()),
        }
    }

    /// Writes the first `count` waiting frames.
    fn write(&mut self, count: usize) -> std::io::Result<()> {
        let rest = self.waiting.split_off(count);
        let frames = std::mem::replace(&mut self.waiting, rest);
        let mut times: Vec<i64> = frames.iter().map(|frame| frame.time).collect();
        times.sort_unstable();
        let [.., last] = times[..] else {
            return Ok(());
        };
        // At the end of the file, guess that the last frame lasts as long as the one before.
        let usual = match times[..] {
            [.., before, last] => last - before,
            _ => 0,
        };
        let next = self.waiting.iter().map(|frame| frame.time).min();
        let end = next.unwrap_or(last + usual).max(last);
        self.pieces += 1;
        let piece = mux::fragment(self.pieces, &frames, end);
        self.file.write_all(&piece)?;
        self.saved.bytes += piece.len();
        self.saved.frames += frames.len();
        self.saved.damaged += frames.iter().filter(|frame| frame.is_damaged).count();
        self.saved.seconds = end as f64 / self.clock;
        Ok(())
    }

    fn finish(mut self) -> std::io::Result<Saved> {
        self.write(self.waiting.len())?;
        self.file.sync_all()?;
        Ok(self.saved)
    }
}
