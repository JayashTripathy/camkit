//! Runs the program, and watches its streams with Retina, an independent RTSP client.

use futures::StreamExt;
use retina::client::{PlayOptions, Session, SessionOptions, SetupOptions, Transport};
use retina::codec::{CodecItem, FrameFormat};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Server {
    process: Child,
    url: String,
}

impl Server {
    fn start(clip: &str, options: &[&str]) -> Self {
        let mut process = Command::new(env!("CARGO_BIN_EXE_camkit"))
            .args(["serve", &file(clip), "--port", "0", "--path", "cam/1"])
            .args(options)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(process.stdout.take().unwrap()).lines();
        let url = lines.find_map(|line| line.ok().filter(|line| line.starts_with("rtsp://")));
        let url = url.expect("the program prints its URL");
        Self { process, url }
    }

    /// Sends raw requests, and returns all replies.
    fn ask(&self, requests: &str) -> String {
        let address = self.url["rtsp://".len()..].split('/').next().unwrap();
        let mut socket = TcpStream::connect(address).unwrap();
        let timeout = Some(Duration::from_secs(10));
        socket.set_read_timeout(timeout).unwrap();
        socket.write_all(requests.as_bytes()).unwrap();
        socket.shutdown(std::net::Shutdown::Write).unwrap();
        let mut replies = Vec::new();
        socket.read_to_end(&mut replies).unwrap();
        String::from_utf8_lossy(&replies).into_owned()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn file(clip: &str) -> String {
    format!("{}/tests/data/{clip}", env!("CARGO_MANIFEST_DIR"))
}

struct Received {
    data: Vec<u8>,
    is_keyframe: bool,
    /// In 1/90000 s since the first frame.
    time: i64,
    at: Instant,
}

/// Up to `count` frames, fewer if the stream ends.
async fn watch(url: &str, count: usize) -> Vec<Received> {
    let options = SessionOptions::default();
    let mut session = Session::describe(url.parse().unwrap(), options).await.unwrap();
    let setup = SetupOptions::default()
        .transport(Transport::Tcp(Default::default()))
        .frame_format(FrameFormat::MP4);
    session.setup(0, setup).await.unwrap();
    let playing = session.play(PlayOptions::default()).await.unwrap();
    let mut playing = playing.demuxed().unwrap();
    let mut frames = Vec::new();
    while frames.len() < count {
        let item = tokio::time::timeout(Duration::from_secs(10), playing.next());
        match item.await.expect("the stream stalled") {
            Some(Ok(CodecItem::VideoFrame(frame))) => {
                assert_eq!(frame.loss(), 0);
                frames.push(Received {
                    is_keyframe: frame.is_random_access_point(),
                    time: frame.timestamp().elapsed(),
                    at: Instant::now(),
                    data: frame.into_data(),
                });
            }
            Some(Ok(_)) => {}
            Some(Err(e)) => panic!("{e}"),
            None => break,
        }
    }
    frames
}

#[tokio::test]
async fn every_frame_arrives_unchanged_and_on_time() {
    for (clip, keyframes) in [
        ("h264.mp4", [0, 20, 40]),
        // Its keyframes are stored before frames that are shown earlier ("open GOP").
        ("h265.mp4", [0, 17, 39]),
        ("fragmented.mp4", [0, 20, 40]),
    ] {
        let server = Server::start(clip, &["--once"]);
        let frames = watch(&server.url, usize::MAX).await;
        assert_eq!(frames.len(), 50, "{clip}");

        let stored = std::fs::read(file(clip)).unwrap();
        let mut search = 0;
        for (i, frame) in frames.iter().enumerate() {
            assert_eq!(frame.is_keyframe, keyframes.contains(&i), "{clip} frame {i}");
            // Each one is in the file exactly, after the one before.
            let found =
                stored[search..].windows(frame.data.len()).position(|bytes| bytes == frame.data);
            search += found.unwrap_or_else(|| panic!("{clip} frame {i} differs")) + 1;
        }
        // All display times, once each.
        let first = frames.iter().map(|frame| frame.time).min().unwrap();
        let mut times: Vec<i64> = frames.iter().map(|frame| frame.time - first).collect();
        assert!(!times.is_sorted(), "{clip} should have B-frames");
        times.sort();
        assert_eq!(times, (0..50).map(|n| n * 3600).collect::<Vec<_>>(), "{clip}");
        let took = frames[49].at - frames[0].at;
        assert!((1.8..2.5).contains(&took.as_secs_f32()), "{clip} took {took:?}");
    }
}

#[tokio::test]
async fn loops_continue_for_players_that_join_later() {
    let server = Server::start("h264.mp4", &["--loop"]);
    let url = server.url.clone();
    let first = tokio::spawn(async move { watch(&url, 130).await });
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let late = watch(&server.url, 80).await;
    let first = first.await.unwrap();

    assert!(late[0].is_keyframe);
    assert!(late[0].data != first[0].data, "should join partway");
    let joined = late[0].data == first[20].data;
    assert!(joined, "should join at the last keyframe");
    for frames in [first, late] {
        let start = frames.iter().map(|frame| frame.time).min().unwrap();
        let mut times: Vec<i64> = frames.iter().map(|frame| frame.time - start).collect();
        times.sort();
        // No gap or repeat where the video starts again. The last few still wait for B-frames.
        for (n, time) in times[..frames.len() - 4].iter().enumerate() {
            assert_eq!(*time, n as i64 * 3600);
        }
    }
}

#[test]
fn requests_get_the_right_answers() {
    let server = Server::start("h264.mp4", &[]);
    let url = &server.url;
    let status = |method: &str, url: &str, headers: &str| {
        let reply = server.ask(&format!("{method} {url} RTSP/1.0\r\nCSeq: 7\r\n{headers}\r\n"));
        assert!(reply.contains("\r\nCSeq: 7\r\n"), "{reply}");
        reply.split(' ').nth(1).unwrap().to_string()
    };
    assert_eq!(status("OPTIONS", "*", ""), "200");
    assert_eq!(status("DESCRIBE", url, ""), "200");
    assert_eq!(status("DESCRIBE", &format!("{url}/?a=b"), ""), "200");
    assert_eq!(status("DESCRIBE", &format!("{url}23"), ""), "404");
    assert_eq!(status("PLAY", url, ""), "455");
    assert_eq!(status("PAUSE", url, ""), "501");
    let multicast = "Transport: RTP/AVP;multicast\r\n";
    assert_eq!(status("SETUP", &format!("{url}/trackID=1"), multicast), "461");
    assert!(server.ask("GET / HTTP/1.1\r\n\r\n").starts_with("RTSP/1.0 400"));
}

#[test]
fn bad_files_are_explained() {
    let folder = std::env::temp_dir().join(format!("camkit-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join("bad.mp4");
    let good = std::fs::read(file("h264.mp4")).unwrap();
    let error = |bytes: &[u8]| {
        std::fs::write(&path, bytes).unwrap();
        // Nothing can listen here, so a file that is accepted also ends with an error.
        let output = Command::new(env!("CARGO_BIN_EXE_camkit"))
            .arg("serve")
            .arg(&path)
            .args(["--host", "192.0.2.1"])
            .output()
            .unwrap();
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains("error: ") && !error.contains("panicked"), "{error}");
        error
    };
    assert!(error(b"").contains("not an MP4"));
    assert!(error(b"plain text, not a video").contains("not an MP4"));
    assert!(error(&good[..good.len() - 2000]).contains("is cut off"));
    let renamed = |from: &[u8], to: &[u8]| {
        let at = good.windows(from.len()).rposition(|bytes| bytes == from);
        [&good[..at.unwrap()], to, &good[at.unwrap() + to.len()..]].concat()
    };
    assert!(error(&renamed(b"avc1\0\0\0", b"vp09\0\0\0")).contains("\"vp09\""));
    // Damage anywhere in the index must not crash the program.
    let index = good.windows(4).position(|bytes| bytes == b"moov").unwrap();
    for at in (index..index + 1500).step_by(7) {
        let mut damaged = good.clone();
        damaged[at] ^= 0xff;
        error(&damaged);
    }
    std::fs::remove_dir_all(&folder).unwrap();
}

/// The address in a URL, for connecting by hand.
fn address(url: &str) -> String {
    url["rtsp://".len()..].split('/').next().unwrap().to_string()
}

/// Plays over TCP by hand, and returns the SSRC and sequence number of each video packet that
/// arrives within `time`, with when it arrived, and its timestamp.
fn packets(url: &str, time: Duration) -> Vec<(u32, u16, Instant, u32)> {
    let mut socket = TcpStream::connect(address(url)).unwrap();
    socket.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
    let requests = format!(
        "SETUP {url}/trackID=1 RTSP/1.0\r\nCSeq: 1\r\nTransport: RTP/AVP/TCP;interleaved=0-1\r\n\r\n"
    );
    socket.write_all(requests.as_bytes()).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    socket.write_all(format!("PLAY {url} RTSP/1.0\r\nCSeq: 2\r\n\r\n").as_bytes()).unwrap();
    let (start, mut data, mut found) = (Instant::now(), Vec::new(), Vec::new());
    while start.elapsed() < time {
        let mut buffer = [0; 65536];
        match socket.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => data.extend(&buffer[..n]),
            Err(_) => {}
        }
        // Take out whole packets; skip the replies to the requests.
        loop {
            match data.iter().position(|b| *b == b'$') {
                Some(at) if data.len() >= at + 4 => {
                    let size = usize::from(u16::from_be_bytes([data[at + 2], data[at + 3]]));
                    if data.len() < at + 4 + size {
                        break;
                    }
                    let packet = &data[at + 4..at + 4 + size];
                    if data[at + 1] == 0 {
                        let ssrc = u32::from_be_bytes(packet[8..12].try_into().unwrap());
                        let sequence = u16::from_be_bytes([packet[2], packet[3]]);
                        let timestamp = u32::from_be_bytes(packet[4..8].try_into().unwrap());
                        found.push((ssrc, sequence, Instant::now(), timestamp));
                    }
                    data.drain(..at + 4 + size);
                }
                _ => break,
            }
        }
    }
    found
}

#[tokio::test]
async fn frozen_cameras_send_nothing_then_go_on_live() {
    let server = Server::start("h264.mp4", &["--loop", "--fault", "freeze@1:1.5"]);
    let frames = watch(&server.url, 60).await;
    let gaps: Vec<_> = frames.windows(2).map(|pair| pair[1].at - pair[0].at).collect();
    let longest = gaps.iter().enumerate().max_by_key(|(_, gap)| **gap).unwrap();
    assert!(*longest.1 > Duration::from_millis(1200), "no freeze: {:?}", longest.1);
    // What comes first after it starts the picture again, and skips what was missed, back to
    // the last keyframe: well over one frame (3600) later.
    let after = &frames[longest.0 + 1];
    assert!(after.is_keyframe);
    assert!(after.time - frames[longest.0].time > 36_000);
}

#[test]
fn rebooted_cameras_drop_players_and_refuse_connections() {
    let server = Server::start("h264.mp4", &["--loop", "--fault", "reboot@1:1.5"]);
    let start = Instant::now();
    let found = packets(&server.url, Duration::from_secs(3));
    let last = found.last().unwrap().2 - start;
    assert!((0.8..1.4).contains(&last.as_secs_f32()), "dropped at {last:?}");
    // Refused now, until it is up again. Players and the port go at the same moment, but in their
    // own tasks, so wait for both.
    std::thread::sleep(Duration::from_millis(200));
    let refused = TcpStream::connect(address(&server.url));
    assert!(refused.is_err(), "connected during the reboot");
    std::thread::sleep((start + Duration::from_secs(3)).saturating_duration_since(Instant::now()));
    let reply = server.ask(&format!("DESCRIBE {} RTSP/1.0\r\nCSeq: 1\r\n\r\n", server.url));
    assert!(reply.starts_with("RTSP/1.0 200"), "{reply}");
}

#[test]
fn busy_cameras_and_failing_logins_turn_players_away() {
    let server = Server::start("h264.mp4", &["--fault", "busy@0:1", "--fault", "auth@1:1"]);
    let describe = || {
        let reply = server.ask(&format!("DESCRIBE {} RTSP/1.0\r\nCSeq: 1\r\n\r\n", server.url));
        reply.split(' ').nth(1).unwrap().to_string()
    };
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(describe(), "503");
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(describe(), "401");
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(describe(), "200");
}

#[test]
fn jumps_change_the_ssrc_and_sequence() {
    let server = Server::start("h264.mp4", &["--loop", "--fault", "jump@1"]);
    let found = packets(&server.url, Duration::from_secs(2));
    let changes: Vec<_> = found.windows(2).filter(|pair| pair[0].0 != pair[1].0).collect();
    assert_eq!(changes.len(), 1, "one jump");
    let (before, after) = (changes[0][0], changes[0][1]);
    assert_ne!(after.1, before.1.wrapping_add(1));
}

/// Connects and asks to describe the stream, without waiting for the answer.
fn ask_and_wait(url: &str) -> TcpStream {
    let mut socket = TcpStream::connect(address(url)).unwrap();
    socket.write_all(format!("DESCRIBE {url} RTSP/1.0\r\nCSeq: 1\r\n\r\n").as_bytes()).unwrap();
    socket
}

#[test]
fn vanished_cameras_go_silent_then_reset_connections() {
    let server = Server::start("h264.mp4", &["--fault", "vanish@1:2"]);
    let start = Instant::now();
    // A player gets video until it vanishes, and is then left hanging, not disconnected.
    let url = server.url.clone();
    let player = std::thread::spawn(move || packets(&url, Duration::from_secs(2)));
    std::thread::sleep(Duration::from_millis(1500));
    // New ones connect, but hear nothing.
    let mut waiting = ask_and_wait(&server.url);
    waiting.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
    let quiet = waiting.read(&mut [0; 100]).unwrap_err().kind();
    assert!(matches!(quiet, std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut));
    let last = player.join().unwrap().last().unwrap().2 - start;
    assert!((0.8..1.3).contains(&last.as_secs_f32()), "last video at {last:?}");
    // Back, it has forgotten the connection.
    waiting.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let error = waiting.read(&mut [0; 100]).unwrap_err().kind();
    assert_eq!(error, std::io::ErrorKind::ConnectionReset);
    assert!(start.elapsed() > Duration::from_millis(2800));
    let reply = server.ask(&format!("DESCRIBE {} RTSP/1.0\r\nCSeq: 1\r\n\r\n", server.url));
    assert!(reply.starts_with("RTSP/1.0 200"), "{reply}");
}

#[test]
fn one_vanished_camera_leaves_the_others_alone() {
    let mut process = Command::new(env!("CARGO_BIN_EXE_camkit"))
        .args(["serve", &file("h264.mp4"), "--port", "0", "--json", "--streams", "3"])
        .args(["--fault", "live1-2=vanish@0"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    // Kept open, so that camkit can go on writing to it.
    let mut output = BufReader::new(process.stdout.take().unwrap());
    output.read_line(&mut line).unwrap();
    let ready: serde_json::Value = serde_json::from_str(&line).unwrap();
    let server = Server { process, url: ready["url"].as_str().unwrap().to_string() };
    std::thread::sleep(Duration::from_millis(200));
    let base = server.url.trim_end_matches('1');
    let mut gone = ask_and_wait(&format!("{base}2"));
    gone.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
    assert!(gone.read(&mut [0; 100]).is_err());
    let reply = server.ask(&format!("DESCRIBE {base}3 RTSP/1.0\r\nCSeq: 1\r\n\r\n"));
    assert!(reply.starts_with("RTSP/1.0 200"), "{reply}");
}

#[test]
fn lost_packets_leave_gaps_in_the_sequence() {
    let server = Server::start("h264.mp4", &["--fault", "loss:30%@0:2"]);
    let start = Instant::now();
    let found = packets(&server.url, Duration::from_secs(4));
    let (during, after): (Vec<_>, Vec<_>) =
        found.iter().partition(|p| p.2 - start < Duration::from_secs(2));
    let share = |packets: &[&(u32, u16, Instant, u32)]| {
        let sent = packets.last().unwrap().1.wrapping_sub(packets[0].1) as f64 + 1.0;
        1.0 - packets.len() as f64 / sent
    };
    assert!((0.1..0.5).contains(&share(&during)), "lost {}", share(&during));
    let after = &after[1..];
    assert_eq!(share(after), 0.0, "still losing after it is over");
}

#[test]
fn clock_steps_move_timestamps_but_not_the_sequence() {
    let server = Server::start("h264.mp4", &["--fault", "clock:-10@1"]);
    let found = packets(&server.url, Duration::from_secs(2));
    let mut steps = Vec::new();
    for pair in found.windows(2) {
        assert_eq!(pair[0].0, pair[1].0, "the SSRC changed");
        assert_eq!(pair[1].1, pair[0].1.wrapping_add(1), "a gap in the sequence");
        let step = pair[1].3.wrapping_sub(pair[0].3) as i32;
        // B-frames also go back, but only by a few frames.
        if step < -450_000 {
            steps.push(step);
        }
    }
    assert_eq!(steps.len(), 1, "{steps:?}");
    // Back 10 s, and on by one frame of 1/25 s, or several if B-frames come out of order.
    assert!((-900_000..=-900_000 + 5 * 3600).contains(&steps[0]), "{steps:?}");
}

#[test]
fn faults_say_when_they_start_and_end() {
    let output = Command::new(env!("CARGO_BIN_EXE_camkit"))
        .args(["serve", &file("h264.mp4"), "--port", "0", "--json", "--time", "1.5"])
        .args(["--fault", "live=freeze@0.2:0.5"])
        .output()
        .unwrap();
    let lines: Vec<serde_json::Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .filter(|line: &serde_json::Value| line["event"] == "fault")
        .collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[0]["fault"], "freeze");
    assert_eq!(lines[0]["state"], "started");
    assert_eq!(lines[0]["path"], "/live");
    assert_eq!(lines[0]["seconds"], 0.5);
    assert_eq!(lines[1]["state"], "ended");

    let wrong = Command::new(env!("CARGO_BIN_EXE_camkit"))
        .args(["serve", &file("h264.mp4"), "--fault", "cam9=freeze@1"])
        .output()
        .unwrap();
    assert_eq!(wrong.status.code(), Some(2));
}

#[test]
fn repeated_reboots_come_back_each_time() {
    let server = Server::start("h264.mp4", &["--fault", "reboot@0.5:0.5/1.5"]);
    let start = Instant::now();
    let is_up = |seconds: f64| {
        let at = start + Duration::from_secs_f64(seconds);
        std::thread::sleep(at.saturating_duration_since(Instant::now()));
        TcpStream::connect(address(&server.url)).is_ok()
    };
    // Down from 0.5 to 1, 2 to 2.5, 3.5 to 4…
    assert_eq!([0.75, 1.25, 2.25, 2.75, 3.75].map(is_up), [false, true, false, true, false]);

    let output = Command::new(env!("CARGO_BIN_EXE_camkit"))
        .args(["serve", &file("h264.mp4"), "--port", "0", "--json", "--time", "2.9"])
        .args(["--fault", "jump@0.2/1"])
        .output()
        .unwrap();
    let jumps = String::from_utf8(output.stdout).unwrap().matches("\"event\":\"fault\"").count();
    assert_eq!(jumps, 3, "at 0.2, 1.2 and 2.2 s");
}
