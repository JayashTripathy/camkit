//! WS-Discovery: the part that makes the cameras appear when a VMS scans the network. It listens
//! on the discovery multicast group and answers a Probe with the address of each camera's device
//! service.
//!
//! One responder in one process answers for every camera, so a plain bind to the discovery port
//! and a group join are enough — no socket options or separate processes. Replies go out on a
//! second, unicast socket whose source address the kernel picks per client, because the
//! group-bound receive socket cannot send a correct unicast reply.

use super::{soap, Config, DISCOVERY_PORT, MULTICAST};
use std::io;
use std::net::Ipv4Addr;
use std::sync::Arc;
use tokio::net::UdpSocket;

/// The receive socket, bound to the discovery group, and the reply socket.
pub struct Sockets {
    receive: UdpSocket,
    reply: UdpSocket,
}

pub async fn bind() -> io::Result<Sockets> {
    let receive = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, DISCOVERY_PORT)).await?;
    receive.join_multicast_v4(MULTICAST, Ipv4Addr::UNSPECIFIED)?;

    // A plain unicast socket: the kernel chooses the source address by the route to each client, so
    // the reply (and any Hello to the group) carries the address the client can reach us at.
    let reply = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    reply.set_multicast_loop_v4(true).ok();
    Ok(Sockets { receive, reply })
}

pub async fn run(sockets: Sockets, configs: Vec<Arc<Config>>) {
    let Sockets { receive, reply } = sockets;

    // Announce each camera once, for players that listen rather than probe.
    for config in &configs {
        let hello = soap::hello(config, config.advertised(MULTICAST.into()));
        let _ = reply.send_to(hello.as_bytes(), (MULTICAST, DISCOVERY_PORT)).await;
    }

    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let (size, from) = match receive.recv_from(&mut buffer).await {
            Ok(received) => received,
            Err(_) => continue,
        };
        let message = String::from_utf8_lossy(&buffer[..size]);
        if soap::operation(&message).as_deref() != Some("Probe") || !wants_us(&message) {
            continue;
        }
        let probe_id = soap::element_text(&message, "MessageID").unwrap_or_default();
        // Each camera answers for itself, the way separate real cameras on the subnet would.
        for config in &configs {
            let advertised = config.advertised(from.ip());
            let answer = soap::probe_match(config, advertised, probe_id);
            let _ = reply.send_to(answer.as_bytes(), from).await;
        }
    }
}

/// A Probe may filter by device type. With no filter we answer; with one, only if it asks for the
/// kind of device we are.
fn wants_us(message: &str) -> bool {
    match soap::element_text(message, "Types") {
        Some(types) if !types.is_empty() => {
            types.contains("NetworkVideoTransmitter") || types.contains("Device")
        }
        _ => true,
    }
}
