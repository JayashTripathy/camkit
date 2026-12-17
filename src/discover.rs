//! `camkit discover`: find ONVIF cameras on the local network, the same scan a VMS does. Sends a
//! WS-Discovery probe to the ONVIF multicast group and lists every camera that answers, with the
//! address of its device service.

use crate::color;
use crate::json::{object, Json};
use crate::onvif::{self, DISCOVERY_PORT, MULTICAST};
use crate::problem::Problem;
use crate::stop::say;
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::time::{timeout_at, Instant};

/// One camera that answered: the address its reply came from and what it told us about itself.
struct Camera {
    /// What makes two replies the same camera: its endpoint id, or its source address if it gave
    /// none.
    key: String,
    source: IpAddr,
    found: onvif::Found,
}

pub async fn run(time: Option<Duration>, is_json: bool) -> Result<(), Problem> {
    let wait = time.unwrap_or(Duration::from_secs(3));
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.map_err(|e| {
        Problem::CannotListen(format!("cannot open a UDP socket for discovery: {e}"))
    })?;
    // So a camera served by `serve --onvif` on this same host is found too.
    socket.set_multicast_loop_v4(true).ok();

    if !is_json {
        say!(
            "{}",
            color::dim(format!("Scanning for ONVIF cameras for {} s…", wait.as_secs().max(1)))
        );
    }

    // Send the probe twice: UDP may drop it, and a camera may miss the first.
    let probe = onvif::probe();
    for _ in 0..2 {
        let _ = socket.send_to(probe.as_bytes(), (MULTICAST, DISCOVERY_PORT)).await;
    }

    let mut cameras: Vec<Camera> = Vec::new();
    let deadline = Instant::now() + wait;
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let (size, from) = match timeout_at(deadline, socket.recv_from(&mut buffer)).await {
            Ok(Ok(received)) => received,
            Ok(Err(_)) => continue,
            // The listening window is over.
            Err(_) => break,
        };
        let message = String::from_utf8_lossy(&buffer[..size]);
        for found in onvif::parse_matches(&message) {
            let key = match found.endpoint.is_empty() {
                true => from.to_string(),
                false => found.endpoint.clone(),
            };
            if cameras.iter().any(|camera| camera.key == key) {
                continue;
            }
            cameras.push(Camera { key, source: from.ip(), found });
        }
    }

    report(&cameras, is_json);
    Ok(())
}

fn report(cameras: &[Camera], is_json: bool) {
    if is_json {
        let list: Vec<Json> = cameras.iter().map(camera_json).collect();
        say!(
            "{}",
            object! {
                "ok" => true,
                "count" => cameras.len(),
                "cameras" => list,
            }
        );
        return;
    }

    say!("");
    for camera in cameras {
        let found = &camera.found;
        let name = found.name.as_deref().unwrap_or("(no name given)");
        say!("{}  {name}", color::bold(color::url(address_of(camera))));
        if let Some(hardware) = &found.hardware {
            say!("    {} {hardware}", color::dim("model:   "));
        }
        if let Some(location) = &found.location {
            say!("    {} {location}", color::dim("location:"));
        }
        match found.xaddrs.first() {
            Some(xaddr) => say!("    {}", color::url(xaddr)),
            None => say!("    {}", color::dim("(gave no device-service address)")),
        }
    }
    say!("");
    match cameras.len() {
        0 => {
            say!("{}", color::warn("No ONVIF cameras answered."));
            say!(
                "{}",
                color::dim(
                    "They may be on another subnet, or multicast may be blocked. A camera you can \
                     reach by address still works with `camkit check rtsp://…`."
                )
            );
        }
        1 => say!("{}", color::ok("Found 1 camera.")),
        n => say!("{}", color::ok(format!("Found {n} cameras."))),
    }
}

fn camera_json(camera: &Camera) -> Json {
    let found = &camera.found;
    object! {
        "address" => address_of(camera),
        "name" => found.name.clone(),
        "hardware" => found.hardware.clone(),
        "location" => found.location.clone(),
        "endpoint" => found.endpoint.as_str(),
        "types" => found.types.clone(),
        "device_service" => found.xaddrs.first().map(String::as_str),
        "xaddrs" => found.xaddrs.iter().map(|x| Json::from(x.as_str())).collect::<Vec<_>>(),
        "source" => camera.source.to_string(),
    }
}

/// The address to show for a camera: the host in its device-service URL, or the address its reply
/// came from if it gave none.
fn address_of(camera: &Camera) -> String {
    camera
        .found
        .xaddrs
        .first()
        .and_then(|xaddr| host_of(xaddr))
        .unwrap_or_else(|| camera.source.to_string())
}

/// The host part of an `http://host[:port]/…` URL, keeping IPv6 brackets and dropping any port.
fn host_of(url: &str) -> Option<String> {
    let authority = url.split("://").nth(1)?.split('/').next()?;
    if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']')?;
        return Some(format!("[{}]", &rest[..end]));
    }
    let host = authority.split(':').next().unwrap_or(authority);
    (!host.is_empty()).then(|| host.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn camera(xaddr: &str, source: [u8; 4]) -> Camera {
        Camera {
            key: xaddr.into(),
            source: source.into(),
            found: onvif::Found {
                xaddrs: if xaddr.is_empty() { vec![] } else { vec![xaddr.into()] },
                ..Default::default()
            },
        }
    }

    #[test]
    fn shows_the_host_from_the_device_service_url() {
        let cam = camera("http://192.168.1.64:8000/onvif/device_service", [10, 0, 0, 1]);
        assert_eq!(address_of(&cam), "192.168.1.64");
    }

    #[test]
    fn keeps_ipv6_brackets_and_drops_the_port() {
        assert_eq!(host_of("http://[fe80::1]:8000/x").as_deref(), Some("[fe80::1]"));
    }

    #[test]
    fn falls_back_to_the_source_address() {
        let cam = camera("", [192, 168, 1, 90]);
        assert_eq!(address_of(&cam), "192.168.1.90");
    }
}
