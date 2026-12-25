//! A fake RTSP camera in one command, with the tools to check real ones.

mod address;
mod auth;
mod check;
mod cli;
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
    fps: Option<f64>,
    streams: Option<usize>,
    name: Option<String>,
    id: Option<String>,
    faults: Vec<serve::fault::Fault>,
    json: bool,
}

enum Outcome {
    Worked,
    /// Clap said why already.
    WrongUsage,
    /// It said so already.
    Failed,
}

enum Failure {
    Usage(String),
    Problem(Problem),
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
    let arguments: Vec<OsString> = std::env::args_os().collect();
    // Before anything else, so that a usage error is JSON too.
    *is_json = arguments.iter().skip(1).any(|argument| argument == "--json");
    let (command, options) = match cli::parse(arguments, *is_json) {
        cli::Parsed::Run(command, options) => (command, *options),
        cli::Parsed::Done { wrong_usage: false } => return Ok(Outcome::Worked),
        cli::Parsed::Done { wrong_usage: true } => return Ok(Outcome::WrongUsage),
        cli::Parsed::WrongUsage(message) => return Err(Failure::Usage(message)),
    };
    let json = options.json;
    Ok(match command {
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

/// Each camera, and each player, takes open files: sockets, and the video file. macOS allows a
/// process 256 by default, too few for a few hundred cameras with ONVIF. Most servers raise the
/// limit as far as the system lets them, and so does `serve`.
#[cfg(unix)]
fn allow_more_open_files() {
    // SAFETY: plain calls with a pointer to a local value.
    unsafe {
        let mut limit: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 || limit.rlim_cur >= limit.rlim_max
        {
            return;
        }
        let current = limit.rlim_cur;
        limit.rlim_cur = limit.rlim_max;
        // macOS refuses more than its per-process maximum even when the hard limit is higher.
        if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0 {
            limit.rlim_cur = limit.rlim_max.min(10240).max(current);
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
}

async fn serve(options: Options) -> Result<(), Failure> {
    #[cfg(unix)]
    allow_more_open_files();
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
    if !options.onvif && (options.name.is_some() || options.id.is_some()) {
        return Err(Failure::Usage("--name and --id are for --onvif".into()));
    }

    // One camera, or a numbered set sharing the listener. Looping cameras start at different points
    // in the clip, so their keyframes and packets do not all fire at once.
    let paths: Vec<String> = match count {
        1 => vec![format!("/{base}")],
        n => (1..=n).map(|i| format!("/{base}{i}")).collect(),
    };
    let faults: Result<Vec<_>, _> = options.faults.iter().map(|f| f.among(&paths)).collect();
    let faults = faults.map_err(|e| Failure::Usage(format!("--fault: {e}")))?;
    for fault in faults.iter().filter_map(|fault| fault.paths.as_ref()) {
        if let Some(path) = fault.iter().find(|path| !paths.contains(path)) {
            let there = match paths.as_slice() {
                [one] => one.clone(),
                [first, .., last] => format!("{first} to {last}"),
                [] => String::new(),
            };
            let message = format!("--fault: there is no camera at {path}; there is {there}");
            return Err(Failure::Usage(message));
        }
    }
    let now = Instant::now();
    // A file is opened once and shared by every camera. A test pattern is drawn per camera, each
    // labelled with its path, so streams can be told apart; those share nothing.
    let shared = match feed {
        Feed::File(file) => {
            let video = serve::source::open(file, options.fps.unwrap_or(25.0))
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
    let faults = Arc::new(serve::fault::Schedule::new(faults, Instant::now()));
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
        let machine = onvif::machine();
        let base_name = match (&options.name, feed) {
            (Some(name), _) => name.clone(),
            (None, Feed::File(file)) => file
                .file_stem()
                .map_or_else(|| "camera".into(), |s| s.to_string_lossy().into_owned()),
            (None, Feed::Testsrc(_)) => "testsrc".to_string(),
        };
        // One ONVIF service per camera, each on its own port from --onvif-port upward, each its own
        // identity. One responder (built inside onvif::start) answers a scan for all of them.
        let onvif_base = options.onvif_port.unwrap_or(8000);
        let configs: Vec<onvif::Config> = streams
            .iter()
            .enumerate()
            .map(|(i, stream)| {
                // Not random, so a VMS knows the camera again after a restart.
                let seed = match &options.id {
                    Some(id) => format!("id|{id}|{}", stream.path),
                    None => format!("{machine}|{}|{}", onvif_base + i as u16, stream.path),
                };
                let device_uuid = onvif::device_uuid(&seed);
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
        let started = onvif::start(configs, Arc::clone(&faults))
            .await
            .map_err(|e| Problem::CannotListen(e.to_string()))?;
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
    let streams = serve::Streams { list: streams, is_json: options.json, faults };
    let serving = serve::serve(listener, Arc::new(streams));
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
        Ok(Outcome::WrongUsage) => return ExitCode::from(2),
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
