//! A fake RTSP camera in one command, with the tools to check real ones.

mod address;
mod auth;
mod check;
mod client;
mod color;
mod discover;
mod info;
mod json;
mod media;
mod mux;
mod onvif;
mod playing;
mod problem;
mod record;
mod sdp;
mod serve;
mod sps;
mod stop;
mod watch;

use address::Address;
use auth::Login;
use client::Transport;
use json::object;
use playing::Source;
use problem::Problem;
use std::ffi::OsString;
use std::net::IpAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use stop::say;
use tokio::net::TcpListener;
use tokio::time::Instant;

const HELP: &str = "\
A fake RTSP camera in one command, with the tools to check, watch and record real ones.

Usage: camkit <COMMAND> [OPTIONS]

Commands:
  serve  <FILE>        Be a fake camera: serve an MP4 file as an RTSP stream
  discover             Find ONVIF cameras on the local network and show their addresses
  check  <URL>         Find out step by step why a camera does or does not work
  info   <URL>         Show codec, size, frame rate, bitrate, keyframes and sound
  watch  <URL>         Measure how stable a stream is, every second
  record <URL> <FILE>  Save a stream to an MP4 file, without encoding it again

`camkit <COMMAND> --help` shows the options of a command.

For scripts and AI agents:
  --json       Every command has it. Results go to stdout, as one JSON object, or one per line
               from `watch` and `serve`. Failures have error.code, error.message, error.advice
  --time <S>   Ends `watch`, `record` and `serve`, which otherwise run until stopped
  RTSP_LOGIN   Environment variable with user:password, to keep it out of command lines
  Exit codes   0 worked, 1 did not work, 2 wrong usage. Nothing ever asks for input

Examples:
  camkit serve video.mp4 --loop
  camkit discover
  camkit check 'rtsp://admin:secret@192.168.1.10/stream1'
  camkit info rtsp://192.168.1.10/stream1 --login admin:secret --json
  camkit watch rtsp://192.168.1.10/stream1 --time 60 --json
  camkit record rtsp://192.168.1.10/stream1 clip.mp4 --time 30
";

const CLIENT_HELP: &str = "  \
  --login <USER:PASSWORD>  Login, if it is not in the URL. Also read from RTSP_LOGIN
  --tcp, --udp             How to get the video
  --timeout <S>            Seconds to wait for an answer or for video [default: 10]
  --json                   Print JSON
";

const CHECK_HELP: &str = "\
Find out step by step why a camera does or does not work.

Usage: camkit check [OPTIONS] <URL>

Tries the address, RTSP, login and path, then waits for a picture over TCP and over UDP. One of
them is enough for exit code 0. A wrong password is tried only once, as more can lock a camera.

Options:
";

const DISCOVER_HELP: &str = "\
Find ONVIF cameras on the local network and show each one's address and device service.

Usage: camkit discover [OPTIONS]

Sends a WS-Discovery probe to the ONVIF multicast group and lists every camera that answers.
Cameras on another subnet, or behind a firewall that blocks multicast, do not appear even when
`camkit check` can still reach them by their address.

With --json, prints one object with a `count` and a `cameras` array.

Options:
    --time <S>               Seconds to listen for answers [default: 3]
    --json                   Print JSON
";

const INFO_HELP: &str = "\
Show codec, size, frame rate, bitrate, keyframes and sound. Takes 3 to 12 seconds to measure.

Usage: camkit info [OPTIONS] <URL>

Options:
";

const WATCH_HELP: &str = "\
Measure how stable a stream is, reconnecting when it breaks, and sum up at the end.

Usage: camkit watch [OPTIONS] <URL>

With --json, prints one object per line, with `event` one of: connected, sample, disconnected,
cannot_connect, summary. The summary has `stable`: true if nothing was lost, stalled or broke.

Options:
    --time <S>               Stop after this many seconds [default: at Ctrl-C]
    --every <S>              Seconds between lines [default: 1]
";

const RECORD_HELP: &str = "\
Save a stream to an MP4 file, without encoding it again. Video only, no sound.

Usage: camkit record [OPTIONS] <URL> <FILE>

The file can be played even if recording is cut off. It starts at the first keyframe.

Options:
    --time <S>               Seconds of video to record [default: until Ctrl-C]
    --force                  Replace the file if it exists
";

const SERVE_HELP: &str = "\
Be a camera: serve an MP4 or MOV file with H.264 or H.265 video as an RTSP stream.

Usage: camkit serve [OPTIONS] <FILE>
       camkit serve --testsrc[=WIDTHxHEIGHT@FPS] [OPTIONS]

With --streams N, one process serves N cameras over one port, at paths /live1 … /liveN (from
--path), sharing the file (or a per-stream labelled test pattern). With --onvif each is its own
discoverable ONVIF camera, on its own port from --onvif-port upward.

With --json, the first line has `event` ready and the `url`, and a line follows for whatever a
player does. Port 0 picks a free port.

Options:
    --testsrc[=WxH@FPS]      Serve a built-in colour-bar test pattern instead of a file, so no MP4
                             is needed [default: 640x480@25]. Uncompressed, so use it to test one
                             or a few streams, not for density
    --streams <N>            Serve N cameras at once over one port, at /live1 … /liveN [default: 1]
  -l, --loop                 Play forever, the same to everyone, like a live camera. Without it,
                             each player gets the video once, from the start
  -p, --port <PORT>          Port to listen on [default: 8554]
    --path <PATH>            Path in the stream's URL [default: /live]
    --host <IP>              Address to listen on [default: 127.0.0.1, this computer only].
                             0.0.0.0 lets the whole network watch
    --login <USER:PASSWORD>  Ask players for this login. Also read from RTSP_LOGIN
    --onvif                  Also answer ONVIF discovery, so a VMS finds and adds the camera on
                             its own. One responder serves every camera on the host
    --onvif-port <PORT>      Port for the ONVIF service [default: 8000]
    --advertise <IP>         Address to put in ONVIF replies, for hosts where it cannot be guessed
    --time <S>               Stop after this many seconds [default: at Ctrl-C]
    --json                   Print JSON
";

/// All options of all commands. Each command accepts only its own.
#[derive(Default)]
struct Options {
    values: Vec<OsString>,
    login: Option<Login>,
    transport: Option<Transport>,
    timeout: Option<Duration>,
    time: Option<Duration>,
    every: Option<Duration>,
    force: bool,
    is_loop: bool,
    port: Option<u16>,
    host: Option<IpAddr>,
    path: Option<String>,
    onvif: bool,
    onvif_port: Option<u16>,
    advertise: Option<IpAddr>,
    testsrc: Option<String>,
    streams: Option<usize>,
    json: bool,
}

enum Outcome {
    Worked,
    /// It said so already.
    Failed,
}

enum Failure {
    Usage(String),
    Problem(Problem),
}

impl From<lexopt::Error> for Failure {
    fn from(error: lexopt::Error) -> Self {
        Failure::Usage(error.to_string())
    }
}

impl From<Problem> for Failure {
    fn from(problem: Problem) -> Self {
        Failure::Problem(problem)
    }
}

impl From<bool> for Outcome {
    fn from(worked: bool) -> Self {
        match worked {
            true => Outcome::Worked,
            false => Outcome::Failed,
        }
    }
}

fn parse(
    parser: &mut lexopt::Parser,
    allowed: &[&str],
    values: usize,
    is_json: &mut bool,
) -> Result<Options, Failure> {
    use lexopt::prelude::*;
    let mut options = Options::default();
    while let Some(argument) = parser.next()? {
        let name = match argument {
            Value(value) if options.values.len() < values => {
                options.values.push(value);
                continue;
            }
            Short('l') => "loop".to_string(),
            Short('p') => "port".to_string(),
            Long(name) => name.to_string(),
            _ => return Err(argument.unexpected().into()),
        };
        if name != "json" && !allowed.contains(&name.as_str()) {
            return Err(Failure::Usage(format!("this command has no option --{name}")));
        }
        let mut seconds = || -> Result<Option<Duration>, Failure> {
            let seconds: f64 = parser.value()?.parse()?;
            // Also says no to "nan" and to more than a century.
            match seconds > 0.0 && seconds < 4e9 {
                true => Ok(Some(Duration::from_secs_f64(seconds))),
                false => Err(Failure::Usage(format!("--{name} must be more than 0 seconds"))),
            }
        };
        match name.as_str() {
            "json" => (options.json, *is_json) = (true, true),
            "tcp" => options.transport = Some(Transport::Tcp),
            "udp" => options.transport = Some(Transport::Udp),
            "timeout" => options.timeout = seconds()?,
            "time" => options.time = seconds()?,
            "every" => options.every = seconds()?,
            "force" => options.force = true,
            "loop" => options.is_loop = true,
            "port" => options.port = Some(parser.value()?.parse()?),
            "host" => options.host = Some(parser.value()?.parse()?),
            "path" => options.path = Some(parser.value()?.string()?),
            "onvif" => options.onvif = true,
            "onvif-port" => options.onvif_port = Some(parser.value()?.parse()?),
            "streams" => {
                let count: usize = parser.value()?.parse()?;
                if count == 0 {
                    return Err(Failure::Usage("--streams must be at least 1".into()));
                }
                options.streams = Some(count);
            }
            "advertise" => options.advertise = Some(parser.value()?.parse()?),
            // Takes an optional spec only as --testsrc=WxH@FPS; bare --testsrc uses the defaults.
            "testsrc" => {
                let spec = parser.optional_value().map(|v| v.string()).transpose()?;
                options.testsrc = Some(spec.unwrap_or_default());
            }
            "login" => options.login = Some(Login::parse(&parser.value()?.string()?)),
            _ => return Err(Failure::Usage(format!("unknown option --{name}"))),
        }
    }
    if options.login.is_none() {
        let login = std::env::var("RTSP_LOGIN").ok();
        options.login = login.filter(|login| !login.is_empty()).map(|login| Login::parse(&login));
    }
    Ok(options)
}

impl Options {
    fn source(&self) -> Result<Source, Failure> {
        let url = self.values.first();
        let url =
            url.ok_or_else(|| Failure::Usage("give the URL of a camera, rtsp://...".into()))?;
        let mut address = Address::parse(&url.to_string_lossy())?;
        if address.login.is_none() {
            address.login = self.login.clone();
        }
        Ok(Source {
            address,
            transport: self.transport.unwrap_or(Transport::Tcp),
            limit: self.timeout.unwrap_or(Duration::from_secs(10)),
        })
    }
}

async fn run(is_json: &mut bool) -> Result<Outcome, Failure> {
    let mut arguments: Vec<OsString> = std::env::args_os().skip(1).collect();
    // Before anything else, so that a usage error is JSON too.
    *is_json = arguments.iter().any(|argument| argument == "--json");
    let wants = |names: [&str; 2]| arguments.iter().any(|a| names.iter().any(|name| a == name));
    let (wants_help, wants_version) = (wants(["-h", "--help"]), wants(["-V", "--version"]));
    let command = match arguments.first() {
        Some(first) if !first.to_string_lossy().starts_with('-') => {
            arguments.remove(0).to_string_lossy().into_owned()
        }
        _ => String::new(),
    };
    let client = ["login", "tcp", "udp", "timeout"];
    let (help, has_client_options, more, values): (_, _, &[&str], _) = match command.as_str() {
        "discover" => (DISCOVER_HELP, false, &["time"], 0),
        "check" => (CHECK_HELP, true, &[], 1),
        "info" => (INFO_HELP, true, &[], 1),
        "watch" => (WATCH_HELP, true, &["time", "every"], 1),
        "record" => (RECORD_HELP, true, &["time", "force"], 2),
        "serve" => {
            let more = &[
                "login",
                "loop",
                "port",
                "path",
                "host",
                "time",
                "onvif",
                "onvif-port",
                "advertise",
                "testsrc",
                "streams",
            ];
            (SERVE_HELP, false, more, 1)
        }
        "" if wants_version => {
            say!("camkit {}", env!("CARGO_PKG_VERSION"));
            return Ok(Outcome::Worked);
        }
        "help" => {
            print!("{HELP}");
            return Ok(Outcome::Worked);
        }
        "" if wants_help => {
            print!("{HELP}");
            return Ok(Outcome::Worked);
        }
        "" => return Err(Failure::Usage("give a command; see camkit --help".into())),
        other => {
            return Err(Failure::Usage(format!(
                "there is no command \"{other}\"; see camkit --help"
            )));
        }
    };
    if wants_help {
        print!("{help}{}", if has_client_options { CLIENT_HELP } else { "" });
        return Ok(Outcome::Worked);
    }
    let client: &[&str] = if has_client_options { &client } else { &[] };
    let allowed = [client, more].concat();
    let mut parser = lexopt::Parser::from_args(arguments);
    let options = parse(&mut parser, &allowed, values, is_json)?;
    let json = options.json;
    Ok(match command.as_str() {
        "discover" => {
            discover::run(options.time, json).await?;
            Outcome::Worked
        }
        "check" => {
            let source = options.source()?;
            let limit = source.limit;
            check::run(source.address, options.transport, limit, json).await.into()
        }
        "info" => {
            info::run(&options.source()?, json).await?;
            Outcome::Worked
        }
        "watch" => {
            let every = options.every.unwrap_or(Duration::from_secs(1));
            watch::run(&options.source()?, json, every, options.time).await?.into()
        }
        "record" => {
            let source = options.source()?;
            let file = options.values.get(1).map(PathBuf::from);
            let file = file.ok_or_else(|| Failure::Usage("give a file to record to".into()))?;
            record::run(&source, &file, options.time, options.force, json).await?.into()
        }
        _ => {
            serve(options).await?;
            Outcome::Worked
        }
    })
}

/// What `serve` is to be a camera from: a file on disk, or a generated test pattern.
enum Feed {
    File(PathBuf),
    Testsrc(serve::testsrc::Spec),
}

async fn serve(options: Options) -> Result<(), Failure> {
    if options.testsrc.is_some() && !options.values.is_empty() {
        return Err(Failure::Usage("give a file or --testsrc, not both".into()));
    }
    let feed = match &options.testsrc {
        Some(spec) => Feed::Testsrc(serve::testsrc::Spec::parse(spec).map_err(Failure::Usage)?),
        None => {
            let file =
                options.values.first().map(PathBuf::from).ok_or_else(|| {
                    Failure::Usage("give an MP4 file to serve, or --testsrc".into())
                })?;
            Feed::File(file)
        }
    };
    let temps = TempFiles::default();
    let result = serve_file(&options, &feed, &temps).await;
    temps.remove();
    result
}

/// Temp files the test source wrote, removed when serving ends and, since `serve` installs no
/// handler of its own, on Ctrl-C or kill.
#[derive(Default, Clone)]
struct TempFiles(Arc<std::sync::Mutex<Vec<PathBuf>>>);

impl TempFiles {
    fn push(&self, path: PathBuf) {
        self.0.lock().unwrap().push(path);
    }
    fn remove(&self) {
        for path in self.0.lock().unwrap().drain(..) {
            let _ = std::fs::remove_file(path);
        }
    }
}

async fn serve_file(options: &Options, feed: &Feed, temps: &TempFiles) -> Result<(), Failure> {
    let base = options.path.as_deref().unwrap_or("live").trim_matches('/').to_string();
    if base.is_empty() || !base.bytes().all(|b| b.is_ascii_graphic() && !b"?#%".contains(&b)) {
        let message = "--path can have only plain letters, digits and symbols";
        return Err(Failure::Usage(message.into()));
    }
    let count = options.streams.unwrap_or(1);
    let host = options.host.unwrap_or([127, 0, 0, 1].into());

    // One camera, or a numbered set sharing the listener. Looping cameras start at different points
    // in the clip, so their keyframes and packets do not all fire at once.
    let paths: Vec<String> = match count {
        1 => vec![format!("/{base}")],
        n => (1..=n).map(|i| format!("/{base}{i}")).collect(),
    };
    let now = Instant::now();
    // A file is opened once and shared by every camera. A test pattern is drawn per camera, each
    // labelled with its path, so streams can be told apart; those share nothing.
    let shared = match feed {
        Feed::File(file) => {
            let video = serve::mp4::open(file)
                .map_err(|e| Problem::File(format!("{}: {e}", file.display())))?;
            if video.is_cut_off {
                eprintln!(
                    "{}: {} is cut off; serving the part that is there",
                    color::warn("warning").on_stderr(),
                    file.display()
                );
            }
            Some((file.clone(), Arc::new(video)))
        }
        Feed::Testsrc(_) => None,
    };
    let loop_secs = match feed {
        Feed::Testsrc(spec) => spec.seconds,
        Feed::File(_) => match &shared {
            Some((_, video)) => f64::from(video.timescale).recip() * video.duration as f64,
            None => 1.0,
        },
    };
    let name = match feed {
        Feed::File(file) => file.display().to_string(),
        Feed::Testsrc(spec) => spec.name(),
    };

    let mut streams: Vec<Arc<serve::Stream>> = Vec::with_capacity(paths.len());
    for (i, path) in paths.iter().enumerate() {
        let phase = match options.is_loop && count > 1 {
            true => Duration::from_secs_f64(loop_secs * i as f64 / count as f64),
            false => Duration::ZERO,
        };
        let (file, video) = match (feed, &shared) {
            (Feed::File(_), Some((file, video))) => (file.clone(), Arc::clone(video)),
            (Feed::Testsrc(spec), _) => {
                let label = path.trim_start_matches('/').to_uppercase();
                let temp =
                    std::env::temp_dir().join(format!("testsrc-{}-{i}.mp4", std::process::id()));
                std::fs::write(&temp, serve::testsrc::mp4(spec, &label))
                    .map_err(|e| Problem::File(format!("cannot write {}: {e}", temp.display())))?;
                temps.push(temp.clone());
                let video = serve::mp4::open(&temp)
                    .map_err(|e| Problem::File(format!("{}: {e}", temp.display())))?;
                (temp, Arc::new(video))
            }
            _ => unreachable!("a file feed always has a shared video"),
        };
        streams.push(Arc::new(serve::Stream {
            file,
            video,
            path: path.clone(),
            is_loop: options.is_loop,
            started: now.checked_sub(phase).unwrap_or(now),
            login: options.login.clone(),
        }));
    }
    // On Ctrl-C or kill, remove whatever the test source wrote.
    let written = temps.0.lock().unwrap().clone();
    if !written.is_empty() {
        stop::delete_on_signal(written);
    }

    // Bind only once the source is known good, so a bad file is explained before a port error.
    let port = options.port.unwrap_or(8554);
    let listener = TcpListener::bind((host, port))
        .await
        .map_err(|e| Problem::CannotListen(format!("cannot listen on {host} port {port}: {e}")))?;
    let address = listener.local_addr();
    let mut address = address.map_err(|e| Problem::CannotListen(e.to_string()))?;
    let is_public = !address.ip().is_loopback();
    if address.ip().is_unspecified() {
        address.set_ip([127, 0, 0, 1].into());
    }

    let about = streams[0].json();
    if options.json {
        for stream in &streams {
            say!(
                "{}",
                object! {
                    "event" => "ready",
                    "url" => format!("rtsp://{address}{}", stream.path),
                    "path" => stream.path.as_str(),
                    "login_needed" => options.login.is_some(),
                    "video" => about.clone(),
                }
            );
        }
    } else {
        let video = &streams[0].video;
        let seconds = video.duration as f64 / f64::from(video.timescale);
        let fps = video.frames.len() as f64 / seconds;
        say!("{}: {:?}, {seconds:.1} s, {fps:.2} fps", color::bold(&name), video.codec);
        if is_public {
            let who = if options.login.is_some() { "with the login" } else { "without a login" };
            say!(
                "{}",
                color::warn(format!(
                    "Anyone on your network can watch {who}, at this computer's address."
                ))
            );
        } else if options.login.is_some() {
            say!("Players need the login you gave.");
        }
        match streams.as_slice() {
            [one] => say!("{}", color::url(format!("rtsp://{address}{}", one.path))),
            [first, .., last] => say!(
                "{count} streams: {} … {}",
                color::url(format!("rtsp://{address}{}", first.path)),
                color::url(format!("rtsp://{address}{}", last.path)),
            ),
            [] => {}
        }
    }
    if options.onvif {
        // Every camera serves the same clip, so its picture details are read once.
        let video = &streams[0].video;
        let picture = video
            .parameters
            .iter()
            .find(|unit| video.codec.kind(unit) == video.codec.sps_kind())
            .and_then(|sps| sps::parse(video.codec, sps));
        let (width, height) = picture.map_or((0, 0), |p| (p.width, p.height));
        let seconds = video.duration as f64 / f64::from(video.timescale);
        let fps = (video.frames.len() as f64 / seconds).round().max(1.0) as u32;
        let codec = match video.codec {
            media::Codec::H264 => "H264",
            _ => "H265",
        };
        let base_name = match feed {
            Feed::File(file) => file
                .file_stem()
                .map_or_else(|| "camera".into(), |s| s.to_string_lossy().into_owned()),
            Feed::Testsrc(_) => "testsrc".to_string(),
        };
        // One ONVIF service per camera, each on its own port from --onvif-port upward, each its own
        // identity. One responder (built inside onvif::start) answers a scan for all of them.
        let onvif_base = options.onvif_port.unwrap_or(8000);
        let configs: Vec<onvif::Config> = streams
            .iter()
            .enumerate()
            .map(|(i, stream)| {
                let device_uuid = onvif::uuid();
                let serial = device_uuid.split('-').next().unwrap_or("00000000").to_uppercase();
                // A stable, locally-administered MAC from the id; systems like Milestone key on it.
                let hex: String = device_uuid.chars().filter(|c| c.is_ascii_hexdigit()).collect();
                let mac = format!(
                    "02:{}:{}:{}:{}:{}",
                    &hex[0..2],
                    &hex[2..4],
                    &hex[4..6],
                    &hex[6..8],
                    &hex[8..10]
                )
                .to_uppercase();
                let name = match count {
                    1 => base_name.clone(),
                    _ => format!("{base_name}-{}", i + 1),
                };
                onvif::Config {
                    bind_host: host,
                    onvif_port: onvif_base + i as u16,
                    rtsp_port: address.port(),
                    path: stream.path.clone(),
                    advertise: options.advertise,
                    host_concrete: (!host.is_loopback() && !host.is_unspecified()).then_some(host),
                    login: options.login.clone(),
                    device: onvif::Device {
                        uuid: device_uuid,
                        serial,
                        mac,
                        name,
                        codec,
                        width,
                        height,
                        fps,
                    },
                }
            })
            .collect();
        let started =
            onvif::start(configs).await.map_err(|e| Problem::CannotListen(e.to_string()))?;
        let service = |port: &u16| format!("http://{}:{port}/onvif/device_service", address.ip());
        if options.json {
            for port in &started.ports {
                say!(
                    "{}",
                    object! {
                        "event" => "onvif",
                        "device_service" => service(port),
                        "discovery" => started.discovery,
                    }
                );
            }
        } else {
            match started.ports.as_slice() {
                [port] if started.discovery => {
                    say!(
                        "{} {}; device service at {}",
                        color::bold("ONVIF:"),
                        color::ok("discoverable on your network"),
                        color::url(service(port))
                    );
                }
                [port] => {
                    say!(
                        "{} service at {} {}",
                        color::bold("ONVIF:"),
                        color::url(service(port)),
                        color::dim("(discovery off; add the camera by this address)")
                    );
                }
                [first, .., last] => {
                    let how = match started.discovery {
                        true => "discoverable on your network",
                        false => "discovery off; add each by its address",
                    };
                    say!(
                        "{} {} cameras {how}; device services on ports {first}–{last} at {}",
                        color::bold("ONVIF:"),
                        started.ports.len(),
                        color::url(address.ip())
                    );
                }
                [] => {}
            }
        }
    }
    let serving =
        serve::serve(listener, Arc::new(serve::Streams { list: streams, is_json: options.json }));
    match options.time {
        Some(time) => {
            let _ = tokio::time::timeout(time, serving).await;
        }
        None => {
            let _ = serving.await;
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    let mut is_json = false;
    let (code, problem, exit) = match run(&mut is_json).await {
        Ok(Outcome::Worked) => return ExitCode::SUCCESS,
        Ok(Outcome::Failed) => return ExitCode::from(1),
        Err(Failure::Usage(message)) => {
            let error = object! { "code" => "usage", "message" => message.as_str() };
            (error, (message, None), 2)
        }
        Err(Failure::Problem(problem)) => {
            (problem.json(), (problem.to_string(), problem.advice()), 1)
        }
    };
    if is_json {
        say!("{}", object! { "ok" => false, "error" => code });
    } else {
        eprintln!("{}: {}", color::bad("error").on_stderr(), problem.0);
        if let Some(advice) = problem.1 {
            eprintln!("{}", color::dim(advice).on_stderr());
        }
    }
    ExitCode::from(exit)
}
