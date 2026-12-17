//! `camkit check`: finds out step by step why a camera does or does not work.

use crate::address::Address;
use crate::client::{Client, Transport};
use crate::color;
use crate::json::{object, Json};
use crate::playing::{describe, video_json, Playing, Source};
use crate::problem::Problem;
use crate::sdp::Track;
use crate::stop::say;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::time::{timeout, Instant};

struct Report {
    is_json: bool,
    steps: Vec<Json>,
    video: Option<Json>,
}

impl Report {
    fn pass(&mut self, name: &'static str, message: String) {
        self.step(name, "ok", "✓", &message, None);
    }

    fn fail(&mut self, name: &'static str, problem: &Problem) {
        self.step(name, "failed", "✗", &problem.to_string(), Some(problem));
    }

    /// Something that does not work, but need not.
    fn warn(&mut self, name: &'static str, problem: &Problem) {
        self.step(name, "warning", "!", &problem.to_string(), Some(problem));
    }

    fn step(
        &mut self,
        name: &'static str,
        result: &'static str,
        mark: &str,
        message: &str,
        problem: Option<&Problem>,
    ) {
        if !self.is_json {
            let mark = match result {
                "ok" => color::ok(mark),
                "failed" => color::bad(mark),
                "warning" => color::warn(mark),
                _ => color::url(mark),
            };
            say!("{mark} {} {message}", color::dim(format!("{name:<8}")));
        }
        self.steps.push(object! {
            "name" => name,
            "result" => result,
            "message" => message,
            "code" => problem.map(Problem::code),
        });
    }
}

/// Checks one transport, or both if none is given.
pub async fn run(
    address: Address,
    transport: Option<Transport>,
    limit: Duration,
    is_json: bool,
) -> bool {
    let mut report = Report { is_json, steps: Vec::new(), video: None };
    let result = steps(&address, transport, limit, &mut report).await;
    let problem = result.as_ref().err();
    if is_json {
        let transports = result.as_ref().cloned().unwrap_or_default();
        let works = |t| transports.contains(&t);
        let result = object! {
            "ok" => problem.is_none(),
            "url" => address.url.as_str(),
            "tcp" => works(Transport::Tcp),
            "udp" => works(Transport::Udp),
            "video" => report.video,
            "steps" => report.steps,
            "error" => problem.map(Problem::json),
        };
        say!("{result}");
        return problem.is_none();
    }
    match &result {
        Ok(works) => {
            let names: Vec<&str> = works.iter().map(|transport| transport.name()).collect();
            say!("\n{}", color::ok(format!("The stream works over {}.", names.join(" and "))));
        }
        Err(problem) => {
            say!("\n{}", color::bad(format!("The stream does not work: {problem}.")));
            if let Some(advice) = problem.advice() {
                say!("{}", color::dim(advice));
            }
        }
    }
    problem.is_none()
}

/// The transports that work, or the first problem that stops all video.
async fn steps(
    address: &Address,
    wanted: Option<Transport>,
    limit: Duration,
    report: &mut Report,
) -> Result<Vec<Transport>, Problem> {
    let started = Instant::now();
    let mut client = match Client::connect(address, limit).await {
        Ok(client) => client,
        Err(problem) => {
            report.fail("connect", &problem);
            if problem == Problem::PortClosed(address.port) {
                suggest_port(address, report).await;
            }
            return Err(problem);
        }
    };
    let took = started.elapsed().as_millis();
    report
        .pass("connect", format!("{} port {} answers after {took} ms", address.host, address.port));

    let hello = client.options().await;
    let is_login = |problem: &Problem| {
        use Problem::*;
        matches!(problem, LoginNeeded | WrongLogin | LoginUnsupported(_) | Forbidden)
    };
    if let Some(problem) = hello.as_ref().err().filter(|problem| !is_login(problem)) {
        report.fail("rtsp", problem);
        return Err(problem.clone());
    }
    let name = client.server.as_ref();
    let name = name.map_or(String::new(), |name| format!(", made by \"{name}\""));
    report.pass("rtsp", format!("speaks RTSP{name}"));

    let tracks = match hello {
        Ok(()) => client.describe().await,
        Err(problem) => Err(problem),
    };
    if let Some(problem) = tracks.as_ref().err().filter(|problem| is_login(problem)) {
        report.fail("login", problem);
        return Err(problem.clone());
    }
    if let Some(kind) = client.login_kind() {
        report.pass("login", format!("accepted ({kind})"));
    } else if tracks.is_ok() {
        report.pass("login", "not needed".into());
    }
    let tracks = tracks.inspect_err(|problem| report.fail("stream", problem))?;
    if !tracks.iter().any(|track| track.kind == "video") {
        report.fail("stream", &Problem::NoVideo);
        return Err(Problem::NoVideo);
    }
    let names: Vec<String> = tracks
        .iter()
        .filter(|track| track.kind != "application")
        .map(|track| format!("{} {}", track.codec(), track.kind))
        .collect();
    report.pass("stream", names.join(", "));

    let (mut works, mut first_problem) = (Vec::new(), None);
    let mut opened = Some((client, tracks));
    for transport in [Transport::Tcp, Transport::Udp] {
        if wanted.is_some_and(|wanted| wanted != transport) {
            continue;
        }
        let name = match transport {
            Transport::Tcp => "tcp",
            Transport::Udp => "udp",
        };
        let source = Source { address: address.clone(), transport, limit };
        match try_transport(&source, opened.take(), report).await {
            Ok(took) => {
                report.pass(name, format!("first picture after {:.1} s", took.as_secs_f32()));
                works.push(transport);
            }
            Err(problem) => {
                // One that works is enough.
                match works.is_empty() {
                    true => report.fail(name, &problem),
                    false => report.warn(name, &problem),
                }
                first_problem.get_or_insert(problem);
            }
        }
    }
    match first_problem {
        Some(problem) if works.is_empty() => Err(problem),
        _ => Ok(works),
    }
}

/// How long the first picture takes. Uses the connection that is open already, if any.
async fn try_transport(
    source: &Source,
    opened: Option<(Client, Vec<Track>)>,
    report: &mut Report,
) -> Result<Duration, Problem> {
    let mut playing = match opened {
        Some((client, tracks)) => Playing::start(client, tracks, source).await?,
        None => Playing::open(source).await?,
    };
    let took = playing.first_picture().await;
    if took.is_ok() && report.video.is_none() {
        let picture = playing.picture();
        report.pass("video", describe(&playing.video, picture.as_ref()));
        report.video = Some(video_json(&playing.video, picture.as_ref()));
    }
    playing.close().await;
    took
}

/// Looks for RTSP on the other usual ports.
async fn suggest_port(address: &Address, report: &mut Report) {
    for port in [554, 8554] {
        let attempt = TcpStream::connect((address.host.as_str(), port));
        let is_open = timeout(Duration::from_secs(1), attempt).await;
        if port != address.port && matches!(is_open, Ok(Ok(_))) {
            let message = format!("port {port} is open; try that one");
            report.step("hint", "hint", "→", &message, None);
        }
    }
}
