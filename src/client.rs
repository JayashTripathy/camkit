//! An RTSP client for cameras. It asks `OPTIONS` first, as some cameras hang up otherwise, tries
//! a wrong password only once, as more tries can lock an account, and forgives sloppy answers.

use crate::address::Address;
use crate::auth::{random, Challenge};
use crate::problem::Problem;
use crate::sdp::{self, Track};
use std::collections::VecDeque;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{lookup_host, tcp, TcpStream, UdpSocket};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::{sleep_until, timeout, timeout_at, Instant};

/// Most bytes in an answer, so that a broken server cannot fill the memory.
const MAX_ANSWER: u64 = 1 << 20;
const REPORT_EVERY: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    /// Video inside the RTSP connection.
    Tcp,
    Udp,
}

impl Transport {
    pub fn name(self) -> &'static str {
        match self {
            Transport::Tcp => "TCP",
            Transport::Udp => "UDP",
        }
    }
}

pub struct Response {
    status: u16,
    reason: String,
    /// Names in small letters.
    headers: Vec<(String, String)>,
    body: String,
}

impl Response {
    fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + Clone {
        let headers = self.headers.iter().filter(move |h| h.0 == name);
        headers.map(|h| h.1.as_str())
    }

    fn header(&self, name: &str) -> Option<&str> {
        let mut headers = self.headers.iter();
        headers.find(|h| h.0 == name).map(|h| h.1.as_str())
    }
}

enum Message {
    Response(Response),
    /// RTP packets and RTCP reports.
    Video(Vec<u8>, Instant),
    Reports(Vec<u8>),
    NotRtsp,
    Closed,
}

/// Where video comes from and reports go, when it is not the RTSP connection.
struct Udp {
    reports: Arc<UdpSocket>,
    server_reports: SocketAddr,
    next_report: Instant,
    ssrc: u32,
}

pub struct Client {
    address: Address,
    write: tcp::OwnedWriteHalf,
    local: IpAddr,
    peer: IpAddr,
    messages: mpsc::Receiver<Message>,
    sender: mpsc::Sender<Message>,
    /// Readers of the sockets. They stop when this is dropped.
    tasks: JoinSet<()>,
    /// How long an answer may take.
    limit: Duration,
    sequence: u32,
    challenge: Option<Challenge>,
    /// How often the challenge was answered.
    answers: u32,
    is_logged_in: bool,
    session: Option<String>,
    keep_alive_every: Duration,
    next_keep_alive: Option<Instant>,
    can_get_parameter: bool,
    /// Video that came while waiting for an answer.
    early: VecDeque<Message>,
    udp: Option<Udp>,
    /// The URL for requests about the whole stream.
    base: String,
    /// What the camera calls itself.
    pub server: Option<String>,
}

impl Client {
    pub async fn connect(address: &Address, limit: Duration) -> Result<Self, Problem> {
        let unknown = || Problem::UnknownHost(address.host.clone());
        let found = lookup_host((address.host.as_str(), address.port));
        let found = timeout(limit, found).await.map_err(|_| unknown())?;
        let found: Vec<SocketAddr> = found.map_err(|_| unknown())?.collect();
        let socket = match timeout(limit, TcpStream::connect(&found[..])).await {
            Ok(Ok(socket)) => socket,
            Ok(Err(e)) if e.kind() == io::ErrorKind::ConnectionRefused => {
                return Err(Problem::PortClosed(address.port));
            }
            Ok(Err(e)) => return Err(Problem::Unreachable(e.to_string())),
            Err(_) => return Err(Problem::Unreachable("no answer".into())),
        };
        let unreachable = |e: io::Error| Problem::Unreachable(e.to_string());
        let _ = socket.set_nodelay(true);
        let local = socket.local_addr().map_err(unreachable)?.ip();
        let peer = socket.peer_addr().map_err(unreachable)?.ip();
        let (read, write) = socket.into_split();
        let (sender, messages) = mpsc::channel(1024);
        let mut tasks = JoinSet::new();
        tasks.spawn(read_messages(read, sender.clone()));
        Ok(Self {
            base: address.url.clone(),
            address: address.clone(),
            write,
            local,
            peer,
            messages,
            sender,
            tasks,
            limit,
            sequence: 0,
            challenge: None,
            answers: 0,
            is_logged_in: false,
            session: None,
            keep_alive_every: Duration::from_secs(25),
            next_keep_alive: None,
            can_get_parameter: false,
            early: VecDeque::new(),
            udp: None,
            server: None,
        })
    }

    /// The kind of login the camera accepted, if it wanted one.
    pub fn login_kind(&self) -> Option<&'static str> {
        let challenge = self.challenge.as_ref().filter(|_| self.is_logged_in);
        challenge.map(Challenge::name)
    }

    async fn send(&mut self, method: &str, url: &str, extra: &str) -> Result<(), Problem> {
        self.sequence += 1;
        let mut request = format!(
            "{method} {url} RTSP/1.0\r\nCSeq: {}\r\nUser-Agent: rtsp-tools/{}\r\n{extra}",
            self.sequence,
            env!("CARGO_PKG_VERSION"),
        );
        if let (Some(challenge), Some(login)) = (&self.challenge, &self.address.login) {
            self.answers += 1;
            let answer = challenge.answer(login, method, url, self.answers);
            request += &format!("Authorization: {answer}\r\n");
        }
        if let Some(session) = &self.session {
            request += &format!("Session: {session}\r\n");
        }
        request += "\r\n";
        match timeout(self.limit, self.write.write_all(request.as_bytes())).await {
            Ok(Ok(())) => Ok(()),
            // Why it closed may still be waiting to be read.
            _ => Err(Problem::Closed),
        }
    }

    async fn response(&mut self, method: &'static str) -> Result<Response, Problem> {
        let end = Instant::now() + self.limit;
        loop {
            match timeout_at(end, self.messages.recv()).await {
                Err(_) => return Err(Problem::NoAnswer(method)),
                Ok(None | Some(Message::Closed)) => return Err(Problem::Closed),
                Ok(Some(Message::NotRtsp)) => return Err(Problem::NotRtsp),
                Ok(Some(Message::Response(response))) => {
                    // An answer to an earlier request is late. Without a number, hope it is ours.
                    let sequence = response.header("cseq").and_then(|n| n.parse().ok());
                    if sequence.unwrap_or(self.sequence) == self.sequence {
                        return Ok(response);
                    }
                }
                Ok(Some(video)) => self.early.push_back(video),
            }
        }
    }

    async fn request(
        &mut self,
        method: &'static str,
        url: &str,
        extra: &str,
    ) -> Result<Response, Problem> {
        for _ in 0..3 {
            let had_challenge = self.challenge.is_some();
            self.send(method, url, extra).await?;
            let response = self.response(method).await?;
            if let Some(server) = response.header("server") {
                self.server = Some(server.into());
            }
            if response.status != 401 {
                self.is_logged_in |= had_challenge;
                return match response.status {
                    200..=299 => Ok(response),
                    403 => Err(Problem::Forbidden),
                    404 => Err(Problem::NotFound),
                    status => {
                        Err(Problem::Rejected { request: method, status, reason: response.reason })
                    }
                };
            }
            let is_stale = self.take_challenge(&response)?;
            // A login that worked before can only be refused because it expired.
            if had_challenge && !is_stale && !self.is_logged_in {
                return Err(Problem::WrongLogin);
            }
        }
        Err(Problem::WrongLogin)
    }

    /// Remembers how to log in. True if the last login was right, but had expired.
    fn take_challenge(&mut self, response: &Response) -> Result<bool, Problem> {
        if self.address.login.is_none() {
            return Err(Problem::LoginNeeded);
        }
        let headers = response.all("www-authenticate");
        let is_stale = headers.clone().any(|header| {
            let header = header.to_ascii_lowercase().replace([' ', '"'], "");
            header.contains("stale=true")
        });
        self.challenge = Some(Challenge::choose(headers).map_err(Problem::LoginUnsupported)?);
        self.answers = 0;
        Ok(is_stale)
    }

    /// Says hello. An error about the login still means that it speaks RTSP.
    pub async fn options(&mut self) -> Result<(), Problem> {
        let url = self.address.url.clone();
        match self.request("OPTIONS", &url, "").await {
            Ok(response) => {
                let methods = response.all("public").collect::<Vec<_>>().join(",");
                self.can_get_parameter = methods.contains("GET_PARAMETER");
                Ok(())
            }
            // Not every camera knows it, and the real requests will tell more.
            Err(Problem::Rejected { .. } | Problem::NotFound) => Ok(()),
            Err(problem) => Err(problem),
        }
    }

    pub async fn describe(&mut self) -> Result<Vec<Track>, Problem> {
        let url = self.address.url.clone();
        let accept = "Accept: application/sdp\r\n";
        let response = self.request("DESCRIBE", &url, accept).await?;
        let base = response.header("content-base");
        let base = base.or(response.header("content-location"));
        if let Some(base) = base.filter(|base| base.contains("://")) {
            self.base = base.into();
        }
        Ok(sdp::parse(&response.body))
    }

    /// The URL of one track.
    fn track_url(&self, track: &Track) -> String {
        match track.control.as_str() {
            "" | "*" => self.base.clone(),
            control if control.contains("://") => control.into(),
            // Even after a `?`: that is what cameras expect, because it is what others do.
            control if self.base.ends_with('/') => format!("{}{control}", self.base),
            control => format!("{}/{control}", self.base),
        }
    }

    pub async fn setup(&mut self, track: &Track, transport: Transport) -> Result<(), Problem> {
        let url = self.track_url(track);
        let (wanted, sockets) = match transport {
            Transport::Tcp => ("RTP/AVP/TCP;unicast;interleaved=0-1".to_string(), None),
            Transport::Udp => {
                let sockets = udp_pair(self.local).await;
                let (video, reports, port) =
                    sockets.map_err(|e| Problem::Unreachable(e.to_string()))?;
                let wanted = format!("RTP/AVP;unicast;client_port={port}-{}", port + 1);
                (wanted, Some((video, reports)))
            }
        };
        let extra = format!("Transport: {wanted}\r\n");
        let response = match self.request("SETUP", &url, &extra).await {
            Err(Problem::Rejected { status: 461, .. }) => {
                return Err(Problem::TransportRefused(transport.name()));
            }
            response => response?,
        };
        if let Some(session) = response.header("session") {
            let (id, rest) = session.split_once(';').unwrap_or((session, ""));
            self.session = Some(id.trim().into());
            let seconds = rest.trim().strip_prefix("timeout=");
            if let Some(seconds) = seconds.and_then(|n| n.trim().parse::<u64>().ok()) {
                self.keep_alive_every = Duration::from_secs((seconds / 2).clamp(1, 25));
            }
        }
        let granted = response.header("transport").unwrap_or_default();
        let is_tcp =
            granted.to_ascii_uppercase().contains("/TCP") || granted.contains("interleaved");
        let Some((video, reports)) = sockets else {
            return match is_tcp || granted.is_empty() {
                true => Ok(()),
                false => Err(Problem::TransportRefused("TCP")),
            };
        };
        let field = |name: &str| {
            let mut fields = granted.split(';');
            fields.find_map(|field| field.trim().strip_prefix(name)?.strip_prefix('='))
        };
        let ports = field("server_port").and_then(|ports| {
            let (video, reports) = ports.split_once('-').unwrap_or((ports, ""));
            let video: u16 = video.parse().ok()?;
            Some((video, reports.parse().unwrap_or(video.wrapping_add(1))))
        });
        if is_tcp {
            return Err(Problem::TransportRefused("UDP"));
        }
        // A camera may send from another address than the one we asked, if it says so.
        let source = field("source").and_then(|source| source.parse().ok());
        let source: IpAddr = source.unwrap_or(self.peer);
        let peer = self.peer;
        let from_camera = move |ip: IpAddr| ip == source || ip == peer;
        let (video_port, reports_port) = ports.unwrap_or((0, 0));
        if video_port != 0 {
            // Opens the way back through a firewall or router on our side.
            let _ = video
                .send_to(&[0x80, 96, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], (source, video_port))
                .await;
        }
        let sender = self.sender.clone();
        self.tasks.spawn(async move {
            let mut buffer = vec![0; 65536];
            while let Ok((size, from)) = video.recv_from(&mut buffer).await {
                let packet = Message::Video(buffer[..size].to_vec(), Instant::now());
                if from_camera(from.ip()) && sender.send(packet).await.is_err() {
                    break;
                }
            }
        });
        let reports = Arc::new(reports);
        let (incoming, sender) = (Arc::clone(&reports), self.sender.clone());
        self.tasks.spawn(async move {
            let mut buffer = vec![0; 65536];
            while let Ok((size, from)) = incoming.recv_from(&mut buffer).await {
                let report = Message::Reports(buffer[..size].to_vec());
                if from_camera(from.ip()) && sender.send(report).await.is_err() {
                    break;
                }
            }
        });
        self.udp = (reports_port != 0).then(|| Udp {
            reports,
            server_reports: (source, reports_port).into(),
            next_report: Instant::now(),
            ssrc: random() as u32,
        });
        Ok(())
    }

    pub async fn play(&mut self) -> Result<(), Problem> {
        let url = self.base.clone();
        self.request("PLAY", &url, "Range: npt=0.000-\r\n").await?;
        self.next_keep_alive = Some(Instant::now() + self.keep_alive_every);
        Ok(())
    }

    /// The next video packet and when it came, or `None` at `end`.
    pub async fn packet(&mut self, end: Instant) -> Result<Option<(Vec<u8>, Instant)>, Problem> {
        loop {
            let now = Instant::now();
            if self.next_keep_alive.is_some_and(|due| due <= now) {
                self.keep_alive().await?;
            }
            if let Some(udp) = self.udp.as_mut().filter(|udp| udp.next_report <= now) {
                udp.next_report = now + REPORT_EVERY;
                // An empty report (RTCP) with our name: we are still here.
                let mut report = vec![0x80, 201, 0, 1];
                report.extend(udp.ssrc.to_be_bytes());
                report.extend([0x81, 202, 0, 5]);
                report.extend(udp.ssrc.to_be_bytes());
                report.extend(b"\x01\x0artsp-tools\0\0\0\0");
                let _ = udp.reports.send_to(&report, udp.server_reports).await;
            }
            let next_report = self.udp.as_ref().map(|udp| udp.next_report);
            let wake = [Some(end), self.next_keep_alive, next_report];
            let wake = wake.into_iter().flatten().min().unwrap_or(end);

            let message = match self.early.pop_front() {
                Some(message) => Some(message),
                None => tokio::select! {
                    biased;
                    message = self.messages.recv() => Some(message.unwrap_or(Message::Closed)),
                    () = sleep_until(wake) => None,
                },
            };
            match message {
                None if Instant::now() >= end => return Ok(None),
                None => {}
                Some(Message::Video(packet, at)) => return Ok(Some((packet, at))),
                Some(Message::Reports(reports)) if says_goodbye(&reports) => {
                    return Err(Problem::Ended);
                }
                Some(Message::Reports(_)) => {}
                // Our login expired, so that did not keep the session alive.
                Some(Message::Response(response)) if response.status == 401 => {
                    if self.take_challenge(&response)? {
                        self.keep_alive().await?;
                    }
                }
                Some(Message::Response(_)) => {}
                Some(Message::NotRtsp | Message::Closed) => {
                    return Err(match self.udp.is_some() && self.was_goodbye_late().await {
                        true => Problem::Ended,
                        false => Problem::Closed,
                    });
                }
            }
        }
    }

    /// With UDP, the message that the stream is over may come after the connection closed.
    async fn was_goodbye_late(&mut self) -> bool {
        let end = Instant::now() + Duration::from_millis(300);
        while let Ok(Some(message)) = timeout_at(end, self.messages.recv()).await {
            if matches!(message, Message::Reports(reports) if says_goodbye(&reports)) {
                return true;
            }
        }
        false
    }

    /// Tells the camera that we are still here. The answer is not waited for.
    async fn keep_alive(&mut self) -> Result<(), Problem> {
        let method = match self.can_get_parameter {
            true => "GET_PARAMETER",
            false => "OPTIONS",
        };
        self.next_keep_alive = Some(Instant::now() + self.keep_alive_every);
        let url = self.base.clone();
        self.send(method, &url, "").await
    }

    /// Frees the camera for others. Errors no longer matter.
    pub async fn close(mut self) {
        if self.session.is_some() {
            self.limit = self.limit.min(Duration::from_secs(1));
            let url = self.base.clone();
            if self.send("TEARDOWN", &url, "").await.is_ok() {
                let _ = self.response("TEARDOWN").await;
            }
        }
    }
}

/// Whether reports (RTCP) contain the message that the stream is over.
fn says_goodbye(mut reports: &[u8]) -> bool {
    while let [_, kind, high, low, ..] = reports {
        if *kind == 203 {
            return true;
        }
        let size = (usize::from(u16::from_be_bytes([*high, *low])) + 1) * 4;
        reports = reports.get(size..).unwrap_or_default();
    }
    false
}

/// Two sockets with neighbouring ports, the first one even, as the standard wants.
pub async fn udp_pair(local: IpAddr) -> io::Result<(UdpSocket, UdpSocket, u16)> {
    let mut error = None;
    for _ in 0..50 {
        let first = UdpSocket::bind((local, 0)).await?;
        let port = first.local_addr()?.port();
        if port % 2 == 1 {
            continue;
        }
        match UdpSocket::bind((local, port + 1)).await {
            Ok(second) => return Ok((first, second, port)),
            Err(e) => error = Some(e),
        }
    }
    Err(error.unwrap_or_else(|| io::Error::other("no free UDP ports")))
}

async fn read_messages(read: tcp::OwnedReadHalf, sender: mpsc::Sender<Message>) {
    let mut read = BufReader::with_capacity(64 * 1024, read);
    let mut is_first = true;
    loop {
        let message = match read_message(&mut read).await {
            Ok(Some(message)) => message,
            Ok(None) => continue,
            Err(e) if e.kind() == io::ErrorKind::InvalidData && is_first => Message::NotRtsp,
            Err(_) => Message::Closed,
        };
        is_first = false;
        let is_last = matches!(message, Message::NotRtsp | Message::Closed);
        if sender.send(message).await.is_err() || is_last {
            return;
        }
    }
}

/// `None` for something we do not need.
async fn read_message(read: &mut (impl AsyncBufReadExt + Unpin)) -> io::Result<Option<Message>> {
    if *read.fill_buf().await?.first().ok_or(io::ErrorKind::UnexpectedEof)? == b'$' {
        let mut header = [0; 4];
        read.read_exact(&mut header).await?;
        let mut data = vec![0; u16::from_be_bytes([header[2], header[3]]).into()];
        read.read_exact(&mut data).await?;
        return Ok(match header[1] {
            0 => Some(Message::Video(data, Instant::now())),
            1 => Some(Message::Reports(data)),
            _ => None,
        });
    }

    let invalid = || io::Error::from(io::ErrorKind::InvalidData);
    let mut limited = read.take(MAX_ANSWER);
    let mut line = Vec::new();
    let mut first = String::new();
    let mut headers: Vec<(String, String)> = Vec::new();
    loop {
        line.clear();
        if limited.read_until(b'\n', &mut line).await? == 0 {
            // Nothing that ends without a whole message was RTSP.
            return Err(invalid());
        }
        // Device names are not always in UTF-8.
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end();
        if first.is_empty() {
            if !text.is_empty() && !text.contains("RTSP/") {
                return Err(invalid());
            }
            first = text.into();
        } else if text.is_empty() {
            break;
        } else if let Some((name, value)) = text.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().into()));
        }
    }
    let length = headers.iter().find(|h| h.0 == "content-length");
    let length = length.and_then(|h| h.1.parse::<u64>().ok()).unwrap_or(0);
    if length > limited.limit() {
        return Err(invalid());
    }
    let mut body = vec![0; length as usize];
    limited.read_exact(&mut body).await?;
    // Servers may also send requests. They can be ignored.
    let Some(status) = first.strip_prefix("RTSP/") else {
        return Ok(None);
    };
    let mut words = status.splitn(3, ' ').skip(1);
    Ok(Some(Message::Response(Response {
        status: words.next().and_then(|n| n.parse().ok()).ok_or_else(invalid)?,
        reason: words.next().unwrap_or_default().into(),
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goodbyes_are_found_after_other_reports() {
        let report = [0x80, 201, 0, 1, 0, 0, 0, 1];
        let goodbye = [0x81, 203, 0, 1, 0, 0, 0, 1];
        assert!(says_goodbye(&[report, goodbye].concat()));
        assert!(!says_goodbye(&report));
        assert!(!says_goodbye(&[0x80, 201, 0xff, 0xff]));
        assert!(!says_goodbye(&[]));
    }

    #[tokio::test]
    async fn messages_of_all_kinds() {
        let data = b"$\x00\x00\x02ab$\x01\x00\x01c$\x05\x00\x01d\
            OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n\r\n\
            \r\nRTSP/1.0 401 Not Today\r\ncSeq:2\r\nX: \xff\r\nContent-Length: 2\r\n\r\nhi";
        let mut read = &data[..];
        let mut seen = Vec::new();
        while !read.is_empty() {
            seen.push(match read_message(&mut read).await.unwrap() {
                Some(Message::Video(data, _)) => format!("video {}", data.len()),
                Some(Message::Reports(_)) => "reports".into(),
                Some(Message::Response(r)) => {
                    format!("{} {} {:?} {}", r.status, r.reason, r.header("cseq"), r.body)
                }
                Some(_) => "end".into(),
                None => "ignored".into(),
            });
        }
        let response = "401 Not Today Some(\"2\") hi";
        assert_eq!(seen, ["video 2", "reports", "ignored", "ignored", response]);
        for bad in [&b"HTTP/1.1 400 Bad\r\n\r\n"[..], b"RTSP/1.0\r\n\r\n", b"RTSP/1.0 200 OK\r\n"] {
            let mut read = bad;
            assert!(read_message(&mut read).await.is_err());
        }
    }
}
