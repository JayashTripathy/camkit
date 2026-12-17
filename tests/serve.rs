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
        let server = Server::start(clip, &[]);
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
