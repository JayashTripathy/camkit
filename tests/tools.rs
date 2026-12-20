//! Runs the commands that watch cameras, against `camkit serve` and against bad servers.

use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

const CAMKIT: &str = env!("CARGO_BIN_EXE_camkit");

fn clip(name: &str) -> String {
    format!("{}/tests/data/{name}", env!("CARGO_MANIFEST_DIR"))
}

/// Runs a command with `--json`. Returns its exit code and lines.
fn camkit(arguments: &[&str]) -> (i32, Vec<Value>) {
    let output = Command::new(CAMKIT)
        .args(arguments)
        .arg("--json")
        .env_remove("RTSP_LOGIN")
        .output()
        .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    let lines = text.lines().map(|line| serde_json::from_str(line).expect(line));
    (output.status.code().unwrap(), lines.collect())
}

struct Camera {
    process: Child,
    url: String,
}

impl Camera {
    fn start(name: &str, options: &[&str]) -> Self {
        let file = match name.contains('/') {
            true => name.to_string(),
            false => clip(name),
        };
        let mut process = Command::new(CAMKIT)
            .args(["serve", &file, "--port", "0", "--json"])
            .args(options)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        let mut output = BufReader::new(process.stdout.take().unwrap());
        output.read_line(&mut line).unwrap();
        let ready: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(ready["event"], "ready");
        let url = ready["url"].as_str().unwrap().into();
        // `output` is closed here, which must not stop the server.
        Self { process, url }
    }

    fn with_login(&self, login: &str) -> String {
        self.url.replace("rtsp://", &format!("rtsp://{login}@"))
    }
}

impl Drop for Camera {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// A server that gives these answers, one per request, then keeps quiet. `CSEQ` is filled in.
fn bad_camera(answers: &'static [&'static str]) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("rtsp://{}/x", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for socket in listener.incoming() {
            let mut socket = socket.unwrap();
            std::thread::spawn(move || {
                for answer in answers {
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        let mut byte = [0];
                        if socket.read(&mut byte).unwrap_or(0) == 0 {
                            return;
                        }
                        request.push(byte[0]);
                    }
                    let request = String::from_utf8_lossy(&request);
                    let sequence = request.lines().find_map(|line| line.strip_prefix("CSeq: "));
                    let answer = answer.replace("CSEQ", sequence.unwrap());
                    let _ = socket.write_all(answer.as_bytes());
                }
                let _ = socket.read_to_end(&mut Vec::new());
            });
        }
    });
    url
}

const OK: &str = "RTSP/1.0 200 OK\r\nCSeq: CSEQ\r\n\r\n";
const VIDEO: &str = "RTSP/1.0 200 OK\r\nCSeq: CSEQ\r\nContent-Length: 51\r\n\r\n\
    v=0\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\n";
const UDP: &str = "RTSP/1.0 200 OK\r\nCSeq: CSEQ\r\nSession: 1\r\n\
    Transport: RTP/AVP;unicast;server_port=9-10\r\n\r\n";

#[test]
fn check_finds_what_is_wrong() {
    let camera = Camera::start("h264.mp4", &["--loop", "--login", "admin:p@ss:1#"]);
    let (code, results) = camkit(&["check", &camera.with_login("admin:p@ss:1#")]);
    let result = &results[0];
    assert_eq!(code, 0);
    assert_eq!(
        (&result["ok"], &result["tcp"], &result["udp"]),
        (&true.into(), &true.into(), &true.into())
    );
    assert_eq!((&result["video"]["width"], &result["video"]["height"]), (&160.into(), &120.into()));
    assert!(!result.to_string().contains("p@ss"), "passwords must not be printed");

    let closed = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        format!("rtsp://{}/x", listener.local_addr().unwrap())
    };
    const SOUND: &str =
        "RTSP/1.0 200 OK\r\nCSeq: CSEQ\r\nContent-Length: 25\r\n\r\nm=audio 0 RTP/AVP 0\r\na=\r\n";
    for (url, problem) in [
        (camera.url.clone(), "login_needed"),
        (camera.with_login("admin:wrong"), "wrong_login"),
        (camera.with_login("admin:p@ss:1#") + "/other", "not_found"),
        (closed, "port_closed"),
        ("rtsp://no-such-host.invalid/x".into(), "unknown_host"),
        ("http://127.0.0.1/".into(), "bad_url"),
        (bad_camera(&["HTTP/1.1 400 Bad Request\r\n\r\n"]), "not_rtsp"),
        (bad_camera(&[]), "no_answer"),
        (bad_camera(&[OK, SOUND]), "no_video"),
        (bad_camera(&[OK, VIDEO, OK, OK]), "no_data"),
        (bad_camera(&[OK, "RTSP/1.0 503 Busy\r\nCSeq: CSEQ\r\n\r\n"]), "rejected"),
    ] {
        let (code, results) = camkit(&["check", &url, "--timeout", "1"]);
        assert_eq!(code, 1, "{problem}");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["ok"], false);
        assert_eq!(results[0]["error"]["code"], problem, "{}", results[0]);
    }
}

#[test]
fn check_tells_udp_that_is_blocked() {
    let url = bad_camera(&[OK, VIDEO, UDP, OK]);
    let (_, results) = camkit(&["check", &url, "--udp", "--timeout", "1"]);
    let error = &results[0]["error"];
    assert_eq!(error["code"], "no_data");
    assert!(error["advice"].as_str().unwrap().contains("firewall"), "{error}");
}

#[test]
fn info_measures() {
    for (name, codec) in [("h264.mp4", "H.264"), ("h265.mp4", "H.265")] {
        let camera = Camera::start(name, &["--loop"]);
        for transport in ["--tcp", "--udp"] {
            let (code, results) = camkit(&["info", &camera.url, transport]);
            assert_eq!(code, 0);
            let video = &results[0]["video"];
            assert_eq!(video["codec"], codec);
            assert_eq!(video["fps"], 25.0, "{name} {transport}");
            assert_eq!(video["b_frames"], true);
            let keyframes = video["keyframe_interval_s"].as_f64().unwrap();
            assert!((0.5..1.0).contains(&keyframes), "{keyframes}");
        }
    }
}

#[test]
fn recordings_equal_the_original() {
    let folder = std::env::temp_dir().join(format!("camkit-record-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    for name in ["h264.mp4", "h265.mp4"] {
        let path = folder.join(name);
        let path = path.to_str().unwrap();
        let camera = Camera::start(name, &["--once"]);
        for transport in ["--tcp", "--udp"] {
            let record = ["record", &camera.url, path, transport, "--force"];
            let (code, results) = camkit(&record);
            assert_eq!(code, 0, "{}", results[0]);
            assert_eq!(results[0]["frames"], 50);
            assert_eq!(results[0]["seconds"], 2.0);
            assert_eq!(results[0]["ended_by"], "stream_ended");
        }
        // Not without being told to.
        let (code, results) = camkit(&["record", &camera.url, path]);
        assert_eq!((code, &results[0]["error"]["code"]), (1, &"file_error".into()));

        // Served again, the recording gives the same video.
        let again = folder.join(format!("again-{name}"));
        let again = again.to_str().unwrap();
        let copy = Camera::start(path, &["--once"]);
        assert_eq!(camkit(&["record", &copy.url, again]).0, 0);
        assert!(std::fs::read(path).unwrap() == std::fs::read(again).unwrap());
    }
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn record_stops_in_time() {
    let path = std::env::temp_dir().join(format!("camkit-time-{}.mp4", std::process::id()));
    let camera = Camera::start("h264.mp4", &["--loop"]);
    let (_, results) = camkit(&["record", &camera.url, path.to_str().unwrap(), "--time", "3"]);
    assert_eq!((&results[0]["ended_by"], &results[0]["ok"]), (&"time".into(), &true.into()));
    let seconds = results[0]["seconds"].as_f64().unwrap();
    assert!((2.9..3.1).contains(&seconds), "{seconds}");
    std::fs::remove_file(path).unwrap();
}

#[test]
fn watch_reports_a_broken_stream() {
    let camera = Camera::start("h264.mp4", &["--loop"]);
    let (code, lines) = camkit(&["watch", &camera.url, "--time", "2.5"]);
    let summary = lines.last().unwrap();
    assert_eq!((code, &lines[0]["event"]), (0, &"connected".into()));
    assert_eq!((&summary["event"], &summary["stable"]), (&"summary".into(), &true.into()));
    assert_eq!(lines.iter().filter(|line| line["event"] == "sample").count(), 2);

    // The server goes away for good.
    let camera = Camera::start("h264.mp4", &["--loop", "--time", "1.5"]);
    let (code, lines) = camkit(&["watch", &camera.url, "--time", "4"]);
    let has = |event: &str| lines.iter().any(|line| line["event"] == event);
    assert_eq!(code, 0);
    assert!(has("disconnected") && has("cannot_connect"), "{lines:?}");
    let summary = lines.last().unwrap();
    assert_eq!((&summary["stable"], &summary["disconnects"]), (&false.into(), &1.into()));
    assert!(summary["offline_s"].as_f64().unwrap() > 1.5, "{summary}");
}

#[test]
fn wrong_usage_has_its_own_exit_code() {
    for arguments in [
        &[][..],
        &["fly"],
        &["check"],
        &["check", "rtsp://h/x", "--force"],
        &["watch", "rtsp://h/x", "--time", "-1"],
        &["record", "rtsp://h/x"],
        &["serve", "a.mp4", "b.mp4"],
    ] {
        let (code, lines) = camkit(arguments);
        assert_eq!((code, &lines[0]["error"]["code"]), (2, &"usage".into()), "{arguments:?}");
    }
    for command in ["check", "info", "watch", "record", "serve"] {
        let help = Command::new(CAMKIT).args([command, "--help"]).output().unwrap();
        let text = String::from_utf8(help.stdout).unwrap();
        assert!(help.status.success() && text.contains(&format!("Usage: camkit {command}")));
    }
}

/// A fake camera that also answers ONVIF, started on free ports.
struct Onvif {
    process: Child,
    /// Held open so the camera's stdout never fills and stops it.
    _output: BufReader<std::process::ChildStdout>,
    /// The RTSP URL from the `ready` line.
    rtsp_url: String,
    /// host:port of the ONVIF service, from the `onvif` line.
    host_port: String,
}

impl Onvif {
    fn start(name: &str, options: &[&str]) -> Self {
        let mut process = Command::new(CAMKIT)
            .args(["serve", &clip(name), "--port", "0", "--onvif", "--onvif-port", "0"])
            .args(["--host", "127.0.0.1", "--json"])
            .args(options)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut output = BufReader::new(process.stdout.take().unwrap());
        let mut event = |name: &str| {
            let mut line = String::new();
            output.read_line(&mut line).unwrap();
            let value: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(value["event"], name);
            value
        };
        let rtsp_url = event("ready")["url"].as_str().unwrap().into();
        let service = event("onvif")["device_service"].as_str().unwrap().to_string();
        let host_port =
            service.strip_prefix("http://").and_then(|rest| rest.split('/').next()).unwrap().into();
        Self { process, _output: output, rtsp_url, host_port }
    }

    /// Calls one operation over SOAP and returns the HTTP status line and the response body.
    fn call(&self, path: &str, body: &str) -> (String, String) {
        let mut socket = TcpStream::connect(&self.host_port).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/soap+xml\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            self.host_port,
            body.len(),
        );
        socket.write_all(request.as_bytes()).unwrap();
        let mut reply = String::new();
        socket.read_to_string(&mut reply).unwrap();
        let (head, body) = reply.split_once("\r\n\r\n").unwrap_or((&reply, ""));
        (head.lines().next().unwrap_or("").into(), body.into())
    }
}

impl Drop for Onvif {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn soap(operation: &str, prefix: &str, namespace: &str) -> String {
    format!(
        "<s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\"><s:Body>\
         <{prefix}:{operation} xmlns:{prefix}=\"{namespace}\"/></s:Body></s:Envelope>"
    )
}

const DEVICE: &str = "http://www.onvif.org/ver10/device/wsdl";
const MEDIA: &str = "http://www.onvif.org/ver10/media/wsdl";

#[test]
fn onvif_leads_a_client_to_the_stream() {
    let camera = Onvif::start("h264.mp4", &[]);

    // The real codec and size come back, read from the clip.
    let (status, profiles) =
        camera.call("/onvif/media_service", &soap("GetProfiles", "trt", MEDIA));
    assert!(status.contains("200"), "{status}");
    assert!(profiles.contains("<tt:Encoding>H264</tt:Encoding>"), "{profiles}");
    assert!(profiles.contains("<tt:Width>160</tt:Width>"), "{profiles}");

    // GetStreamUri hands back the very URL the RTSP server serves.
    let (status, stream) = camera.call("/onvif/media_service", &soap("GetStreamUri", "trt", MEDIA));
    assert!(status.contains("200"), "{status}");
    let uri = format!("<tt:Uri>{}</tt:Uri>", camera.rtsp_url);
    assert!(stream.contains(&uri), "{stream} did not contain {uri}");
}

#[test]
fn onvif_checks_the_login() {
    let camera = Onvif::start("h264.mp4", &["--login", "admin:secret"]);

    // The clock is readable without a login, so a client can set its digest window.
    let clock = soap("GetSystemDateAndTime", "tds", DEVICE);
    assert!(camera.call("/onvif/device_service", &clock).0.contains("200"));

    // Everything else needs the login, which this request does not carry.
    let (status, fault) = camera.call("/onvif/media_service", &soap("GetStreamUri", "trt", MEDIA));
    assert!(status.contains("400"), "{status}");
    assert!(fault.contains("NotAuthorized"), "{fault}");
}
