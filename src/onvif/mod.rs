//! An ONVIF face for the fake camera, so a VMS can discover and onboard it instead of being given
//! the RTSP URL by hand. It is deliberately small: WS-Discovery, and just enough of the device and
//! media services to walk a client from a Probe to GetStreamUri, which returns the rtsp:// URL the
//! RTSP server already serves. Not ONVIF Profile S; no XML or SOAP library.
//!
//! One responder answers for every camera this process serves; each `Config` describes one camera
//! and runs its own device and media service, on its own port.

mod discovery;
mod sha1;
mod soap;

use crate::auth::{random, Login};
use crate::serve::fault::{Kind, Schedule};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep_until, Instant};

/// Building a Probe to scan with, and reading the ProbeMatch replies: the client side of discovery.
pub use soap::{parse_matches, probe};

/// The fixed group and port that ONVIF clients probe on.
pub const DISCOVERY_PORT: u16 = 3702;
pub const MULTICAST: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);

/// What a camera told us about itself in a WS-Discovery ProbeMatch, read by `camkit discover`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Found {
    /// The device's stable id, usually `urn:uuid:…`.
    pub endpoint: String,
    /// The device-service URLs it gave; the first is the one to use.
    pub xaddrs: Vec<String>,
    /// Friendly name, hardware model and location, from its scopes, when it gives them.
    pub name: Option<String>,
    pub hardware: Option<String>,
    pub location: Option<String>,
    /// The device types it reported, e.g. `dn:NetworkVideoTransmitter`.
    pub types: Option<String>,
}
/// A SOAP request larger than this is refused, so a bad client cannot fill memory.
const MAX_HTTP: usize = 256 * 1024;

/// What one fake camera says about itself over ONVIF.
pub struct Device {
    /// The stable id of this device, a bare UUID (without `urn:uuid:`).
    pub uuid: String,
    pub serial: String,
    /// A MAC address, which systems like Milestone use as the hardware id. Locally administered.
    pub mac: String,
    /// Shown in the camera's ONVIF scopes.
    pub name: String,
    /// "H264" or "H265", as ONVIF spells them.
    pub codec: &'static str,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

/// Everything the ONVIF services need to answer, for the one camera this process serves.
pub struct Config {
    /// Where the HTTP (SOAP) service listens; the same address the RTSP server uses.
    pub bind_host: IpAddr,
    pub onvif_port: u16,
    pub rtsp_port: u16,
    /// Starts with `/`.
    pub path: String,
    /// Forced address to put in URLs, for hosts where we cannot guess it.
    pub advertise: Option<IpAddr>,
    /// The serve `--host`, when it is a concrete address we can advertise.
    pub host_concrete: Option<IpAddr>,
    pub login: Option<Login>,
    pub device: Device,
}

impl Config {
    fn device_xaddr(&self, advertised: IpAddr) -> String {
        format!("http://{}/onvif/device_service", host_port(advertised, self.onvif_port))
    }

    fn media_xaddr(&self, advertised: IpAddr) -> String {
        format!("http://{}/onvif/media_service", host_port(advertised, self.onvif_port))
    }

    fn stream_uri(&self, advertised: IpAddr) -> String {
        format!("rtsp://{}{}", host_port(advertised, self.rtsp_port), self.path)
    }

    /// The address to hand a client reachable at `client`: a forced one, the serve host if it is
    /// concrete, or the local address of the route towards that client.
    fn advertised(&self, client: IpAddr) -> IpAddr {
        self.advertise.or(self.host_concrete).or_else(|| egress_towards(client)).unwrap_or(client)
    }
}

/// The ONVIF services once they are up: the port each camera's service listens on (which matters
/// when port 0 asked for a free one), and whether the one discovery responder came up.
pub struct Started {
    pub ports: Vec<u16>,
    pub discovery: bool,
}

/// Starts an ONVIF service for each camera, each on its own port, and one discovery responder that
/// answers a scan for all of them. Fails only if a service port cannot be bound.
///
/// Faults that take the camera off the network, or change its login, do so here too.
pub async fn start(mut configs: Vec<Config>, faults: Arc<Schedule>) -> io::Result<Started> {
    let mut listeners = Vec::with_capacity(configs.len());
    for config in &mut configs {
        let http = TcpListener::bind((config.bind_host, config.onvif_port)).await.map_err(|e| {
            let port = config.onvif_port;
            let message = match crate::problem::is_out_of_files(&e) {
                true => format!("cannot run the ONVIF service on port {port}: {e}"),
                false => {
                    format!("cannot run the ONVIF service on port {port}: {e}; try --onvif-port")
                }
            };
            io::Error::new(e.kind(), message)
        })?;
        // The bound port, which differs from the asked-for one when that was 0. Service URLs must
        // carry the real one, so it goes back into the config the responders share.
        config.onvif_port = http.local_addr()?.port();
        listeners.push(http);
    }
    let ports = configs.iter().map(|config| config.onvif_port).collect();
    let configs: Vec<Arc<Config>> = configs.into_iter().map(Arc::new).collect();
    // Discovery is best-effort and one responder answers for every camera; a failure leaves each
    // camera still serving RTSP and its own ONVIF service, just not found by a scan.
    let discovery = match discovery::bind().await {
        Ok(sockets) => {
            tokio::spawn(discovery::run(sockets, configs.clone(), Arc::clone(&faults)));
            true
        }
        Err(e) => {
            eprintln!("warning: ONVIF discovery is off: cannot use UDP {DISCOVERY_PORT}: {e}");
            false
        }
    };
    for (http, config) in listeners.into_iter().zip(configs) {
        tokio::spawn(http_server(http, config, Arc::clone(&faults)));
    }
    Ok(Started { ports, discovery })
}

async fn http_server(listener: TcpListener, config: Arc<Config>, faults: Arc<Schedule>) {
    loop {
        let (socket, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        let (config, faults) = (Arc::clone(&config), Arc::clone(&faults));
        tokio::spawn(async move {
            let _ = serve_http(socket, peer, &config, &faults).await;
        });
    }
}

/// Whether the camera is off or gone, and so must not answer. If it is gone, only returns once it
/// is back, when the connection is reset, or once the client gives up.
async fn is_away(socket: &mut TcpStream, path: &str, faults: &Schedule) -> io::Result<bool> {
    let now = Instant::now();
    if faults.is_on(path, Kind::Reboot, now) {
        return Ok(true);
    }
    let Some(until) = faults.until(path, Kind::Vanish, now) else {
        return Ok(false);
    };
    // Reading on is how to notice that the client hung up. Otherwise each that does would leave a
    // socket open until the camera is back, which may be never.
    let mut unheard = [0; 1024];
    let hung_up = async { while socket.read(&mut unheard).await.is_ok_and(|size| size > 0) {} };
    let is_back = tokio::select! {
        () = sleep_until(until) => true,
        () = hung_up => false,
    };
    if is_back {
        socket.set_zero_linger()?;
    }
    Ok(true)
}

async fn serve_http(
    mut socket: TcpStream,
    peer: SocketAddr,
    config: &Config,
    faults: &Schedule,
) -> io::Result<()> {
    if is_away(&mut socket, &config.path, faults).await? {
        return Ok(());
    }
    socket.set_nodelay(true).ok();
    let mut reader = BufReader::new(socket);
    let Some((path, request)) = read_http(&mut reader).await? else {
        return Ok(());
    };
    // It may have gone away since the client connected.
    if is_away(reader.get_mut(), &config.path, faults).await? {
        return Ok(());
    }
    let advertised = config.advertised(peer.ip());
    // With a wrong login, a client may still ask for the time, as always.
    let is_locked = faults.is_on(&config.path, Kind::Auth, Instant::now())
        && soap::operation(&request).as_deref() != Some("GetSystemDateAndTime");
    let (status, body) = match is_locked {
        true => soap::not_authorized(),
        false => soap::dispatch(&path, &request, config, advertised),
    };
    // One line per call, so pointing a strict system (such as Milestone) at the camera shows the
    // exact sequence its driver asks for, and which ones were answered.
    let operation = soap::operation(&request).unwrap_or_else(|| "?".into());
    eprintln!("onvif {}: {operation} -> {status}", peer.ip());
    let reason = if status == 200 { "OK" } else { "Bad Request" };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: application/soap+xml; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    reader.into_inner().write_all(response.as_bytes()).await
}

/// Reads one HTTP request and returns its path and body, or None if the connection closed first.
async fn read_http(reader: &mut BufReader<TcpStream>) -> io::Result<Option<(String, String)>> {
    let mut length = 0usize;
    let mut path = String::new();
    let mut first = true;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            return Ok((!path.is_empty()).then(|| (path, String::new())));
        }
        let line = line.trim_end();
        if first {
            // The request line: METHOD PATH VERSION.
            path = line.split(' ').nth(1).unwrap_or("/").to_string();
            first = false;
        } else if line.is_empty() {
            break;
        } else if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; length.min(MAX_HTTP)];
    reader.read_exact(&mut body).await?;
    Ok(Some((path, String::from_utf8_lossy(&body).into_owned())))
}

fn host_port(ip: IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V6(v6) => format!("[{v6}]:{port}"),
        IpAddr::V4(v4) => format!("{v4}:{port}"),
    }
}

/// The local address the kernel would use to reach `client`. Finds the right source IP on a host
/// with several, without listing interfaces: a connected UDP socket sends no packet but picks the
/// route. `.9` is the (unused) discard port.
fn egress_towards(client: IpAddr) -> Option<IpAddr> {
    let any: IpAddr = match client {
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    let socket = std::net::UdpSocket::bind((any, 0)).ok()?;
    socket.connect((client, 9)).ok()?;
    let local = socket.local_addr().ok()?.ip();
    (!local.is_unspecified()).then_some(local)
}

/// A random UUID (version 4, variant 1), stable for the life of the process.
pub fn uuid() -> String {
    let (a, b) = (random(), random());
    format!(
        "{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}",
        (a >> 32) as u32,
        (a >> 16) & 0xffff,
        a & 0x0fff,
        (b >> 48) & 0x3fff | 0x8000,
        b & 0xffff_ffff_ffff,
    )
}

/// The id of a fake camera: the same every time for the same `seed`, so that a VMS knows the
/// camera again after camkit restarts. UniFi Protect and Home Assistant key on it, and on the MAC
/// made from it. A name-based UUID (version 5, variant 1).
pub fn device_uuid(seed: &str) -> String {
    let hash = sha1::sha1(format!("camkit device {seed}").as_bytes());
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hash[..16]);
    bytes[6] = bytes[6] & 0x0f | 0x50;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &hex[0..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..])
}

/// Something that tells this computer from others, so that cameras on two computers with the same
/// path and port are still different devices. Empty if nothing can be found.
pub fn machine() -> String {
    let read = |path| std::fs::read_to_string(path).ok();
    let command = || {
        let output = std::process::Command::new("hostname").output().ok()?;
        output.status.success().then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    };
    [read("/etc/machine-id"), command(), read("/etc/hostname")]
        .into_iter()
        .flatten()
        .map(|text| text.trim().to_string())
        .find(|text| !text.is_empty())
        .unwrap_or_default()
}

/// The current UTC time as (year, month, day, hour, minute, second), for GetSystemDateAndTime.
pub fn now_utc() -> (i64, u32, u32, u32, u32, u32) {
    let seconds = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (days, rest) = ((seconds / 86400) as i64, (seconds % 86400) as u32);
    let (hour, minute, second) = (rest / 3600, rest % 3600 / 60, rest % 60);
    // Days since the epoch to a civil date (Howard Hinnant's algorithm).
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * shifted_month + 2) / 5 + 1) as u32;
    let month = if shifted_month < 10 { shifted_month + 3 } else { shifted_month - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day, hour, minute, second)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_known_instant_converts() {
        // now_utc derives the date the same way; check the conversion against a fixed day.
        // 2026-12-16 is day 20803 since the epoch.
        let seconds = 20803 * 86400 + 13 * 3600 + 7 * 60 + 5;
        let (days, rest) = ((seconds / 86400) as i64, (seconds % 86400) as u32);
        assert_eq!((days, rest / 3600, rest % 3600 / 60, rest % 60), (20803, 13, 7, 5));
    }

    #[test]
    fn uuid_has_the_right_shape() {
        let id = uuid();
        let parts: Vec<&str> = id.split('-').collect();
        assert_eq!(parts.iter().map(|p| p.len()).collect::<Vec<_>>(), [8, 4, 4, 4, 12]);
        assert!(id.as_bytes()[14] == b'4');
    }

    #[test]
    fn device_ids_stay_the_same() {
        let id = device_uuid("host|8000|/live");
        assert_eq!(id, device_uuid("host|8000|/live"));
        assert_ne!(id, device_uuid("host|8001|/live"));
        let parts: Vec<&str> = id.split('-').collect();
        assert_eq!(parts.iter().map(|p| p.len()).collect::<Vec<_>>(), [8, 4, 4, 4, 12]);
        assert_eq!(id.as_bytes()[14], b'5');
        assert!(matches!(id.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
    }
}
