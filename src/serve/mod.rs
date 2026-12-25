//! The RTSP server: answers players, and sends each one the video at the speed it was made for.

pub mod fault;
mod mkv;
pub mod mp4;
mod raw;
mod rtp;
pub mod source;
pub mod testsrc;

use crate::auth::{self, random, Login};
use crate::client::udp_pair;
use crate::json::{object, Json};
use crate::stop::say;
use fault::{Kind, Schedule};
use mp4::Video;
use rtp::Packetizer;
use std::future::pending;
use std::io::{self, SeekFrom};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::fs::File;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader};
use tokio::net::{tcp::OwnedWriteHalf, TcpListener, TcpStream, UdpSocket};
use tokio::sync::mpsc;
use tokio::time::{sleep, sleep_until, timeout, Instant};

/// Most bytes in a request, so that a bad client cannot fill the memory.
const MAX_REQUEST: u64 = 64 * 1024;
/// A player that accepts nothing for this long is gone.
const STUCK: Duration = Duration::from_secs(20);
/// A looping stream skips ahead for a player this far behind, as a camera would.
const TOO_LATE: Duration = Duration::from_secs(5);
const REPORT_EVERY: Duration = Duration::from_secs(5);
/// Seconds after which players of UDP video must send something to show that they still watch.
const SESSION_TIMEOUT: u64 = 60;
/// UDP packets sent at once. More could overflow the buffers on the way.
const UDP_BURST: usize = 32;

/// One RTSP camera: a path, and the video served on it. Several share one process and one port.
pub struct Stream {
    pub file: PathBuf,
    pub video: Arc<Video>,
    /// Starts with `/`.
    pub path: String,
    /// Play forever, the same to everyone, like a camera. Otherwise each player gets the video
    /// once, from its start.
    pub is_loop: bool,
    pub started: Instant,
    /// What players need to log in, if anything.
    pub login: Option<Login>,
}

/// Every camera this process serves, behind one listener. A request names its camera by path.
pub struct Streams {
    pub list: Vec<Arc<Stream>>,
    pub is_json: bool,
    /// Shared with the ONVIF services, which have the same faults.
    pub faults: Arc<Schedule>,
}

impl Streams {
    /// The camera a request path belongs to: its own path, or that path's `trackID`.
    fn find(&self, path: &str) -> Option<&Stream> {
        let path = path.trim_end_matches('/');
        self.list.iter().map(|s| &**s).find(|stream| {
            matches!(path.strip_prefix(stream.path.trim_end_matches('/')), Some("" | "/trackID=1"))
        })
    }

    /// Says what a player does: in words for people, or as JSON for programs. The path tells one
    /// camera's players from another's when several are served.
    fn log(&self, event: &str, path: &str, player: SocketAddr, text: &str) {
        match self.is_json {
            true => say!(
                "{}",
                object! {
                    "event" => event,
                    "path" => path,
                    "player" => player.to_string(),
                    "message" => text,
                }
            ),
            false => eprintln!("{player} {path}: {text}"),
        }
    }

    /// Says when each fault starts and ends, so that a test knows what its players should see.
    async fn announce_faults(&self) {
        let mut after = None;
        while let Some((at, moments)) = self.faults.next_moment(after) {
            sleep_until(at).await;
            after = Some(at);
            for (fault, is_start) in moments {
                match &fault.paths {
                    None => self.announce(fault, "", is_start),
                    Some(paths) => {
                        paths.iter().for_each(|path| self.announce(fault, path, is_start));
                    }
                }
            }
        }
    }

    /// `path` is empty for every camera.
    fn announce(&self, fault: &fault::Fault, path: &str, is_start: bool) {
        let amount = Some(fault.amount).filter(|amount| *amount != 0.0);
        let seconds = fault.length.map(|length| length.as_secs_f64());
        let every = fault.every.map(|every| every.as_secs_f64());
        if self.is_json {
            say!(
                "{}",
                object! {
                    "event" => "fault",
                    "fault" => fault.kind.name(),
                    "state" => if is_start { "started" } else { "ended" },
                    "path" => path,
                    "seconds" => seconds,
                    "every" => every,
                    "amount" => amount,
                }
            );
            return;
        }
        let which = match path {
            "" => "every camera".to_string(),
            path => path.to_string(),
        };
        let mut state = match (is_start, seconds) {
            (false, _) => "over".to_string(),
            (true, Some(0.0)) => "now".to_string(),
            (true, Some(seconds)) => format!("for {seconds} s"),
            (true, None) => "until camkit stops".to_string(),
        };
        if let (true, Some(every)) = (is_start, every) {
            state += &format!(", again every {every} s");
        }
        let what = match (fault.kind, amount) {
            (Kind::Loss, Some(percent)) => format!("loss of {percent}%"),
            (Kind::Clock, Some(seconds)) => format!("clock step of {seconds} s"),
            (kind, _) => kind.name().to_string(),
        };
        eprintln!("fault {what} on {which}: {state}");
    }
}

impl Stream {
    pub fn json(&self) -> Json {
        let seconds = self.video.duration as f64 / f64::from(self.video.timescale);
        object! {
            "codec" => match self.video.codec {
                crate::media::Codec::H264 => "H.264",
                _ => "H.265",
            },
            "seconds" => seconds,
            "fps" => self.video.frames.len() as f64 / seconds,
            "loop" => self.is_loop,
        }
    }

    fn end(&self) -> Option<f64> {
        (!self.is_loop).then(|| self.video.duration as f64 / f64::from(self.video.timescale))
    }

    fn time_of(&self, position: Position) -> i128 {
        self.loop_start(position) + i128::from(self.video.frames[position.frame].dts)
    }

    fn loop_start(&self, position: Position) -> i128 {
        i128::from(position.round) * i128::from(self.video.duration)
    }

    fn to_ticks(&self, time: Duration) -> i128 {
        (time.as_nanos() * u128::from(self.video.timescale) / 1_000_000_000) as i128
    }

    fn to_duration(&self, ticks: i128) -> Duration {
        let nanos = ticks.max(0) * 1_000_000_000 / i128::from(self.video.timescale);
        Duration::from_nanos(nanos as u64)
    }

    /// The last keyframe at or before `time`.
    fn keyframe_at(&self, time: Duration) -> Position {
        let time = self.to_ticks(time);
        let duration = i128::from(self.video.duration);
        let within = (time % duration) as i64;
        let frames = &self.video.frames;
        let after = frames.partition_point(|frame| frame.dts <= within);
        Position {
            round: (time / duration) as u64,
            frame: frames[..after].iter().rposition(|frame| frame.is_keyframe).unwrap_or(0),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Position {
    /// How many times the whole video has played before.
    round: u64,
    frame: usize,
}

pub async fn serve(listener: TcpListener, streams: Arc<Streams>) -> io::Result<()> {
    let announcing = Arc::clone(&streams);
    tokio::spawn(async move { announcing.announce_faults().await });
    let at = listener.local_addr()?;
    let mut listener = Some(listener);
    // Out of open files, the accept call fails for every incoming connection, which would flood the
    // log with the same line. Say it once, with how to fix it, and stay quiet until one is accepted.
    let mut out_of_files = false;
    loop {
        // A reboot of every camera closes the port, so that connecting is refused as with a real
        // one. A reboot of one of several, which share the port, is done per connection instead.
        let reboot = streams.faults.next_reboot_of_all(Instant::now());
        let accepting = async {
            match &listener {
                Some(listener) => listener.accept().await,
                None => pending().await,
            }
        };
        let accepted = tokio::select! {
            accepted = accepting => accepted,
            () = async {
                match reboot {
                    Some((from, _)) => sleep_until(from).await,
                    None => pending().await,
                }
            } => {
                let Some((_, until)) = reboot else { continue };
                // Closed while it is off.
                drop(listener.take());
                sleep_until(until).await;
                listener = Some(listen_again(at).await);
                continue;
            }
        };
        let (socket, address) = match accepted {
            Ok(accepted) => accepted,
            Err(e) if crate::problem::is_out_of_files(&e) => {
                // Each camera and player takes a few open files; some may close soon. Point at the
                // fix, but only the first time, so a run short on files does not bury its own logs.
                if !out_of_files {
                    out_of_files = true;
                    eprintln!(
                        "cannot accept a connection: {e}. Each camera and player needs a few open \
                         files; allow more with `ulimit -n 10240` in the same shell, or serve \
                         fewer --streams."
                    );
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
            Err(e) => {
                eprintln!("cannot accept a connection: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        // Accepting again means files are free; let a later shortage warn afresh.
        out_of_files = false;
        let streams = Arc::clone(&streams);
        tokio::spawn(async move {
            match talk(socket, address, &streams).await {
                // Players often just hang up.
                Ok(()) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                    ) => {}
                Err(e) => streams.log("error", "", address, &e.to_string()),
            }
        });
    }
}

/// The port again after a reboot. Another program may have taken it meanwhile; keep trying.
async fn listen_again(at: SocketAddr) -> TcpListener {
    loop {
        match TcpListener::bind(at).await {
            Ok(listener) => return listener,
            Err(e) => {
                eprintln!("cannot listen on {at} again after the reboot: {e}");
                sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

async fn talk(socket: TcpStream, address: SocketAddr, streams: &Streams) -> io::Result<()> {
    socket.set_nodelay(true)?;
    let local = socket.local_addr()?.ip();
    let (read, write) = socket.into_split();
    let (sender, requests) = mpsc::channel(8);
    let mut session = Session {
        streams,
        stream: None,
        address,
        write,
        local,
        id: format!("{:016x}", random()),
        nonce: format!("{:016x}{:016x}", random(), random()),
        delivery: None,
        player: None,
        last_seen: Instant::now(),
        closes_at: None,
        is_reset: false,
    };
    // Requests are read on the side, because stopping halfway through one would lose it.
    let reading = async {
        let mut read = BufReader::new(read);
        loop {
            let request = match read_request(&mut read).await {
                Ok(Some(request)) => Ok(request),
                Ok(None) => break,
                Err(e) => Err(e),
            };
            let is_last = request.is_err();
            if sender.send(request).await.is_err() || is_last {
                break;
            }
        }
        drop(sender);
        pending::<()>().await
    };
    let result = tokio::select! {
        result = session.run(requests) => result,
        () = reading => Ok(()),
    };
    if session.player.is_some() {
        let path = session.stream.map_or("", |s| s.path.as_str());
        streams.log("stopped", path, address, "stopped");
    }
    if session.is_reset {
        // Dropping the half would close it properly first.
        let _ = session.write.as_ref().set_zero_linger();
        session.write.forget();
    }
    result
}

struct Request {
    method: String,
    url: String,
    headers: Vec<(String, String)>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        let mut headers = self.headers.iter();
        headers.find(|h| h.0 == name).map(|h| h.1.as_str())
    }

    /// The URL without its server and query.
    fn path(&self) -> &str {
        let url = match self.url.split_once("://") {
            Some((_, rest)) => rest.find('/').map_or("/", |at| &rest[at..]),
            None => &self.url,
        };
        url.split('?').next().unwrap_or_default()
    }
}

/// The next request, skipping the reports that players send in between; `None` at the end.
async fn read_request(read: &mut (impl AsyncBufReadExt + Unpin)) -> io::Result<Option<Request>> {
    while read.fill_buf().await?.first() == Some(&b'$') {
        let mut header = [0; 4];
        read.read_exact(&mut header).await?;
        let length = u16::from_be_bytes([header[2], header[3]]);
        read.read_exact(&mut vec![0; length.into()]).await?;
    }

    let mut limited = read.take(MAX_REQUEST);
    let mut lines = Vec::new();
    loop {
        let mut line = String::new();
        if limited.read_line(&mut line).await? == 0 {
            return match lines.is_empty() && limited.limit() > 0 {
                true => Ok(None),
                false => Err(bad_request()),
            };
        }
        match line.trim_end() {
            "" if lines.is_empty() => {} // Some clients put blank lines between requests.
            "" => break,
            line => lines.push(line.to_string()),
        }
    }
    let mut words = lines[0].split(' ');
    let (Some(method), Some(url), Some(version)) = (words.next(), words.next(), words.next())
    else {
        return Err(bad_request());
    };
    if !version.starts_with("RTSP/1.") {
        return Err(bad_request());
    }
    let headers = lines[1..].iter().filter_map(|line| line.split_once(':'));
    let request = Request {
        method: method.into(),
        url: url.into(),
        headers: headers
            .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().into()))
            .collect(),
    };
    if let Some(length) = request.header("content-length") {
        let length = length.parse::<u64>().map_err(|_| bad_request())?;
        if length > limited.limit() {
            return Err(bad_request());
        }
        limited.read_exact(&mut vec![0; length as usize]).await?;
    }
    Ok(Some(request))
}

fn bad_request() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "not an RTSP request")
}

/// One connection.
struct Session<'a> {
    streams: &'a Streams,
    /// The camera this connection asked for, once a request has named one by path.
    stream: Option<&'a Stream>,
    address: SocketAddr,
    /// Our address, as the player sees it.
    local: IpAddr,
    write: OwnedWriteHalf,
    id: String,
    /// A random number that logins to this connection must contain.
    nonce: String,
    /// How the player wants the video, once it has asked for it.
    delivery: Option<Delivery>,
    player: Option<Player>,
    last_seen: Instant,
    /// Set when the video is over.
    closes_at: Option<Instant>,
    /// The connection ends with a reset instead of properly.
    is_reset: bool,
}

enum Delivery {
    /// Inside the RTSP connection, with these numbers for video and reports.
    Tcp(u8, u8),
    /// From these sockets, to these ports of the player.
    Udp { video: UdpSocket, reports: Arc<UdpSocket>, to: (u16, u16) },
}

impl Delivery {
    fn channels(&self) -> (u8, u8) {
        match self {
            Delivery::Tcp(video, reports) => (*video, *reports),
            Delivery::Udp { .. } => (0, 1),
        }
    }
}

/// A video being sent.
struct Player {
    delivery: Delivery,
    file: File,
    packetizer: Packetizer,
    /// Added to RTP timestamps, which should not start at a known number.
    first_tick: u32,
    /// When time 0 of the video was, or would have been.
    origin: Instant,
    next: Position,
    next_report: Instant,
    /// When the last frame was sent, to know what faults started since.
    last_sent: Instant,
}

impl Session<'_> {
    async fn run(&mut self, mut requests: mpsc::Receiver<io::Result<Request>>) -> io::Result<()> {
        loop {
            let faults = &self.streams.faults;
            let path = self.stream.map(|stream| stream.path.as_str());
            // A camera that reboots drops everyone.
            if path.is_some_and(|path| faults.is_on(path, Kind::Reboot, Instant::now())) {
                return Ok(());
            }
            if let Some(until) = path.and_then(|p| faults.until(p, Kind::Vanish, Instant::now())) {
                return self.vanish(&mut requests, until).await;
            }
            let next = |kind| path.and_then(|path| faults.next(path, kind, Instant::now()));
            let off = [next(Kind::Reboot), next(Kind::Vanish)].into_iter().flatten().min();
            let due = self.closes_at.or_else(|| {
                let player = self.player.as_ref()?;
                let stream = self.stream?;
                let time = stream.time_of(player.next);
                let due = player.origin + stream.to_duration(time);
                // A frozen camera sends nothing until it thaws.
                Some(faults.until(&stream.path, Kind::Freeze, due).unwrap_or(due))
            });
            let reports = match &self.player {
                Some(Player { delivery: Delivery::Udp { reports, .. }, .. }) => {
                    Some(Arc::clone(reports))
                }
                _ => None,
            };
            let mut report = [0; 2048];
            tokio::select! {
                biased;
                request = requests.recv() => match request {
                    Some(Ok(request)) => {
                        self.last_seen = Instant::now();
                        if !self.answer(&request).await? {
                            return Ok(());
                        }
                    }
                    Some(Err(e)) => {
                        if e.kind() == io::ErrorKind::InvalidData {
                            self.send(b"RTSP/1.0 400 Bad Request\r\n\r\n").await?;
                        }
                        return Err(e);
                    }
                    None => return Ok(()),
                },
                () = async {
                    match off {
                        Some(off) => sleep_until(off).await,
                        None => pending().await,
                    }
                } => continue,
                from = async {
                    match reports {
                        Some(reports) => reports.recv_from(&mut report).await,
                        None => pending().await,
                    }
                } => if from.is_ok_and(|(_, from)| from.ip() == self.address.ip()) {
                    self.last_seen = Instant::now();
                },
                () = async {
                    match due {
                        Some(due) => sleep_until(due).await,
                        None => pending().await,
                    }
                } => if self.closes_at.is_some() || !self.send_frame().await? {
                    return Ok(());
                },
            }
        }
    }

    /// The camera is gone until `until`: hears nothing and says nothing, but the connection stays,
    /// as when its power or cable is cut. Back, it knows nothing of the connection, and resets it.
    async fn vanish(
        &mut self,
        requests: &mut mpsc::Receiver<io::Result<Request>>,
        until: Instant,
    ) -> io::Result<()> {
        let is_open = tokio::select! {
            () = sleep_until(until) => true,
            () = async { while requests.recv().await.is_some() {} } => false,
        };
        self.is_reset = is_open;
        Ok(())
    }

    async fn send(&mut self, data: &[u8]) -> io::Result<()> {
        timeout(STUCK, self.write.write_all(data))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the player stopped receiving"))?
    }

    /// Sends packets to the player. They are all framed for TCP.
    async fn deliver(&mut self, delivery: &Delivery, mut packets: &[u8]) -> io::Result<()> {
        let Delivery::Udp { video, reports, to } = delivery else {
            return self.send(packets).await;
        };
        let mut count = 0;
        while let [_, channel, high, low, rest @ ..] = packets {
            let size = u16::from_be_bytes([*high, *low]).into();
            let (packet, rest) = rest.split_at(size);
            // UDP may lose packets anyway, so a failure to send one is not special.
            let _ = match channel {
                0 => video.send_to(packet, (self.address.ip(), to.0)).await,
                _ => reports.send_to(packet, (self.address.ip(), to.1)).await,
            };
            packets = rest;
            count += 1;
            if count % UDP_BURST == 0 {
                sleep(Duration::from_millis(1)).await;
            }
        }
        Ok(())
    }

    /// False when the connection should close.
    async fn answer(&mut self, request: &Request) -> io::Result<bool> {
        let path = request.path().trim_end_matches('/');
        let stream = self.streams.find(path);
        // Remember the camera for this connection, so the sending loop knows which video to pace.
        if let Some(found) = stream {
            self.stream = Some(found);
        }
        let is_ours = stream.is_some();
        let now = Instant::now();
        let faults = &self.streams.faults;
        let has_fault = |kind| stream.is_some_and(|s| faults.is_on(&s.path, kind, now));
        if has_fault(Kind::Reboot) {
            // It is off: no answer, and the connection goes.
            return Ok(false);
        }
        let has_vanished = match stream {
            Some(_) => has_fault(Kind::Vanish),
            None => faults.is_on_for_all(Kind::Vanish, now),
        };
        if has_vanished {
            // No answer, and the connection stays.
            return Ok(true);
        }
        let session = format!("Session: {};timeout={SESSION_TIMEOUT}\r\n", self.id);
        let mut body = String::new();
        let mut player = None;
        let authorization = request.header("authorization");
        let is_allowed = !has_fault(Kind::Auth)
            && stream.and_then(|s| s.login.as_ref()).is_none_or(|login| {
                let header = authorization.unwrap_or_default();
                auth::is_allowed(login, header, &request.method, &request.url, &self.nonce)
            });
        let is_busy = has_fault(Kind::Busy) && self.player.is_none();
        let (status, headers) = match request.method.as_str() {
            "DESCRIBE" | "SETUP" | "PLAY" if is_busy => {
                // When it is over, but at least now and then if it never is.
                let until = stream.and_then(|s| faults.until(&s.path, Kind::Busy, now));
                let left = until.map_or(1.0, |until| (until - now).as_secs_f64().ceil());
                let retry = left.clamp(1.0, 60.0);
                ("503 Service Unavailable", format!("Retry-After: {retry}\r\n"))
            }
            // Real cameras tell anyone what they can do, too.
            method if !is_allowed && method != "OPTIONS" => {
                // The first try is always without one, to find out how to log in.
                if authorization.is_some() {
                    self.streams.log("wrong_login", path, self.address, "wrong login");
                }
                ("401 Unauthorized", auth::ask(&self.nonce))
            }
            "OPTIONS" => (
                "200 OK",
                "Public: OPTIONS, DESCRIBE, SETUP, PLAY, GET_PARAMETER, SET_PARAMETER, TEARDOWN\r\n"
                    .to_string(),
            ),
            "GET_PARAMETER" | "SET_PARAMETER" => ("200 OK", session),
            "TEARDOWN" => ("200 OK", session),
            "DESCRIBE" | "SETUP" | "PLAY" if !is_ours => {
                let text = format!("asked for {}, which does not exist", request.path());
                self.streams.log("not_found", path, self.address, &text);
                ("404 Not Found", String::new())
            }
            "DESCRIBE" => {
                let stream = stream.expect("DESCRIBE past the is_ours check has a camera");
                body = rtp::sdp(&stream.video, stream.end());
                let base = request.url.split('?').next().unwrap_or_default();
                let base = base.trim_end_matches('/');
                (
                    "200 OK",
                    format!("Content-Base: {base}/\r\nContent-Type: application/sdp\r\n"),
                )
            }
            "SETUP" if self.player.is_some() => ("455 Method Not Valid in This State", session),
            "SETUP" => match request.header("transport").and_then(wanted) {
                Some(Wanted::Tcp(video, reports)) => {
                    self.delivery = Some(Delivery::Tcp(video, reports));
                    let transport = format!("RTP/AVP/TCP;unicast;interleaved={video}-{reports}");
                    ("200 OK", format!("Transport: {transport}\r\n{session}"))
                }
                Some(Wanted::Udp(video_port, reports_port)) => {
                    let (video, reports, ours) = udp_pair(self.local).await?;
                    // Always to the address that asks, so nobody can aim video at someone else.
                    let to = (video_port, reports_port);
                    let reports = Arc::new(reports);
                    self.delivery = Some(Delivery::Udp { video, reports, to });
                    let transport = format!(
                        "RTP/AVP;unicast;client_port={video_port}-{reports_port};server_port={ours}-{}",
                        ours + 1
                    );
                    ("200 OK", format!("Transport: {transport}\r\n{session}"))
                }
                None => ("461 Unsupported Transport", String::new()),
            },
            "PLAY" if self.player.is_some() => ("200 OK", session),
            "PLAY" => match self.delivery.take() {
                None => ("455 Method Not Valid in This State", String::new()),
                Some(delivery) => {
                    let stream = stream.expect("PLAY past the is_ours check has a camera");
                    let new = self.start(delivery).await?;
                    let base = request.url.split('?').next().unwrap_or_default();
                    let headers = format!(
                        "{session}Range: {}\r\nRTP-Info: url={}/trackID=1;seq={};rtptime={}\r\n",
                        rtp::range(stream.end()),
                        base.trim_end_matches('/'),
                        new.packetizer.sequence,
                        self.timestamp(&new, new.next),
                    );
                    player = Some(new);
                    ("200 OK", headers)
                }
            },
            _ => ("501 Not Implemented", String::new()),
        };
        let cseq = request.header("cseq").unwrap_or("0");
        let length = match body.len() {
            0 => String::new(),
            length => format!("Content-Length: {length}\r\n"),
        };
        let reply = format!("RTSP/1.0 {status}\r\nCSeq: {cseq}\r\n{headers}{length}\r\n{body}");
        self.send(reply.as_bytes()).await?;
        if let Some(new) = player {
            let kind = match new.delivery {
                Delivery::Tcp(..) => "TCP",
                Delivery::Udp { .. } => "UDP",
            };
            let text = format!("playing over {kind}");
            self.streams.log("playing", path, self.address, &text);
            self.player = Some(new);
        }
        Ok(request.method != "TEARDOWN")
    }

    async fn start(&self, delivery: Delivery) -> io::Result<Player> {
        let stream = self.stream.expect("starting playback requires a resolved camera");
        let now = Instant::now();
        // A player needs a keyframe first. Rather than wait for the next one, or send everything
        // since the last one in a burst, play from the last one, that much behind the others.
        let frame = match stream.is_loop {
            true => stream.keyframe_at(now - stream.started).frame,
            false => 0,
        };
        let next = Position { round: 0, frame };
        let random = random();
        let ahead = stream.to_duration(stream.time_of(next));
        Ok(Player {
            packetizer: Packetizer::new(
                stream.video.codec,
                delivery.channels(),
                random as u32,
                (random >> 32) as u16,
            ),
            delivery,
            file: File::open(&stream.file).await?,
            first_tick: (random >> 16) as u32,
            origin: now.checked_sub(ahead).unwrap_or(now),
            next,
            next_report: now,
            last_sent: now,
        })
    }

    fn timestamp(&self, player: &Player, position: Position) -> u32 {
        let stream = self.stream.expect("a timestamp requires a resolved camera");
        let pts = stream.video.frames[position.frame].pts;
        let time = stream.loop_start(position) + i128::from(pts);
        rtp::ticks(time, stream.video.timescale).wrapping_add(player.first_tick)
    }

    /// Sends the next frame. False after the last one.
    async fn send_frame(&mut self) -> io::Result<bool> {
        let Some(mut player) = self.player.take() else {
            return Ok(true);
        };
        let result = self.send_frame_to(&mut player).await;
        self.player = Some(player);
        result
    }

    async fn send_frame_to(&mut self, player: &mut Player) -> io::Result<bool> {
        let stream = self.stream.expect("sending a frame requires a resolved camera");
        let video = &stream.video;
        let now = Instant::now();
        let is_udp = matches!(player.delivery, Delivery::Udp { .. });
        if is_udp && self.last_seen.elapsed() > Duration::from_secs(SESSION_TIMEOUT + 10) {
            return Ok(false);
        }
        let faults = &self.streams.faults;
        let due = stream.to_duration(stream.time_of(player.next));
        if faults.is_on(&stream.path, Kind::Freeze, player.origin + due) {
            // Thawed. A live camera goes on with what it sees now; a video played once goes on
            // where it stopped, later.
            match stream.is_loop {
                true => {
                    let newest = stream.keyframe_at(now - player.origin);
                    player.next = newest.max(player.next);
                }
                false => player.origin += now.saturating_duration_since(player.origin + due),
            }
        }
        if faults.starts_between(&stream.path, Kind::Jump, player.last_sent, now) {
            // As after a restart of the encoder: new numbers, and the next frame a keyframe.
            let random = random();
            let channels = player.delivery.channels();
            player.packetizer =
                Packetizer::new(video.codec, channels, random as u32, (random >> 32) as u16);
            player.first_tick = (random >> 16) as u32;
            if stream.is_loop {
                player.next = stream.keyframe_at(now - player.origin).max(player.next);
            }
            player.next_report = now;
        }
        let step = faults.amount_starting(&stream.path, Kind::Clock, player.last_sent, now);
        if step != 0.0 {
            // Its clock was set: timestamps step, but it is the same stream.
            player.first_tick = player.first_tick.wrapping_add((step * 90_000.0) as i64 as u32);
            player.next_report = now;
        }
        player.last_sent = now;
        let elapsed = now - player.origin;
        let due = stream.to_duration(stream.time_of(player.next));
        if stream.is_loop && elapsed.saturating_sub(due) > TOO_LATE {
            let newest = stream.keyframe_at(elapsed);
            if newest > player.next {
                self.streams.log(
                    "too_slow",
                    &stream.path,
                    self.address,
                    "too slow, skipping ahead",
                );
                player.next = newest;
            }
        }

        let mut out = Vec::new();
        let clock =
            rtp::ticks(stream.to_ticks(elapsed), video.timescale).wrapping_add(player.first_tick);
        if now >= player.next_report {
            player.packetizer.report(&mut out, clock);
            player.next_report = now + REPORT_EVERY;
        }
        let frame = video.frames[player.next.frame];
        let mut data = vec![0; frame.size as usize];
        player.file.seek(SeekFrom::Start(frame.offset)).await?;
        player.file.read_exact(&mut data).await?;
        let units = rtp::units(video, &data, frame.is_keyframe);
        let timestamp = self.timestamp(player, player.next);
        player.packetizer.frame(&mut out, &units, timestamp);
        if let Some(percent) = faults.amount(&stream.path, Kind::Loss, now) {
            out = rtp::lose(&out, player.delivery.channels().0, percent);
        }
        self.deliver(&player.delivery, &out).await?;

        player.next.frame += 1;
        if player.next.frame == video.frames.len() {
            if !stream.is_loop {
                // The last frame is on screen for a while too.
                sleep_until(player.origin + stream.to_duration(video.duration.into())).await;
                let mut out = Vec::new();
                player.packetizer.goodbye(&mut out, clock);
                self.deliver(&player.delivery, &out).await?;
                // Time for the player to see that and to close the connection itself.
                self.closes_at = Some(Instant::now() + Duration::from_secs(1));
                return Ok(true);
            }
            player.next = Position { round: player.next.round + 1, frame: 0 };
        }
        Ok(true)
    }
}

/// How a player wants its video.
#[derive(Debug, PartialEq)]
enum Wanted {
    Tcp(u8, u8),
    Udp(u16, u16),
}

/// The first way we can do of those that a player offers, best first.
fn wanted(transport: &str) -> Option<Wanted> {
    transport.split(',').find_map(|offer| {
        let mut parts = offer.split(';').map(str::trim);
        let protocol = parts.next()?.to_ascii_uppercase();
        let pair = |name: &str| {
            let value = parts.clone().find_map(|part| part.strip_prefix(name))?;
            let (first, second) = value.split_once('-').unwrap_or((value, ""));
            let first = first.trim().parse::<u16>().ok()?;
            let second = second.trim().parse().ok().or(first.checked_add(1))?;
            Some((first, second))
        };
        match protocol.as_str() {
            "RTP/AVP/TCP" => {
                let (video, reports) = match offer.contains("interleaved") {
                    true => pair("interleaved=")?,
                    false => (0, 1),
                };
                Some(Wanted::Tcp(video.try_into().ok()?, reports.try_into().ok()?))
            }
            "RTP/AVP" | "RTP/AVP/UDP" if !offer.contains("multicast") => {
                let (video, reports) = pair("client_port=")?;
                (video > 0 && reports > 0).then_some(Wanted::Udp(video, reports))
            }
            _ => None,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::mp4::Frame;
    use super::*;
    use crate::media::Codec;

    #[test]
    fn players_join_at_the_last_keyframe() {
        let frame = |dts, is_keyframe| Frame { offset: 0, size: 0, dts, pts: dts, is_keyframe };
        let stream = Stream {
            file: PathBuf::new(),
            video: Arc::new(Video {
                codec: Codec::H264,
                parameters: Vec::new(),
                framing: mp4::Framing::Avcc(4),
                timescale: 10,
                frames: vec![frame(0, true), frame(1, false), frame(2, true), frame(3, false)],
                duration: 4,
                is_cut_off: false,
            }),
            path: "/".into(),
            is_loop: true,
            started: Instant::now(),
            login: None,
        };
        let at = |ms| {
            let position = stream.keyframe_at(Duration::from_millis(ms));
            (position.round, position.frame)
        };
        assert_eq!([at(0), at(199), at(200), at(399)], [(0, 0), (0, 0), (0, 2), (0, 2)]);
        assert_eq!([at(400), at(1050)], [(1, 0), (2, 2)]);
    }

    #[test]
    fn transports() {
        use Wanted::*;
        assert_eq!(wanted("RTP/AVP/TCP;unicast;interleaved=2-3"), Some(Tcp(2, 3)));
        assert_eq!(wanted("RTP/AVP;unicast;client_port=5-6, RTP/AVP/TCP"), Some(Udp(5, 6)));
        assert_eq!(wanted("RTP/AVP;multicast, RTP/AVP/TCP"), Some(Tcp(0, 1)));
        assert_eq!(wanted("RTP/AVP/UDP;unicast;client_port=5000"), Some(Udp(5000, 5001)));
        assert_eq!(wanted("RTP/AVP;unicast;client_port=0-1"), None);
        assert_eq!(wanted("RTP/AVP/TCP;interleaved=255"), None);
        assert_eq!(wanted("RTP/SAVP;unicast;client_port=5-6"), None);
    }
}
