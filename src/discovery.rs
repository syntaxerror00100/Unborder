//! Finding other devices on the local network with small UDP broadcasts. Beacons are only
//! hints about where to connect: nothing in them is trusted until the encrypted handshake.

use crate::id::{DeviceId, clean_name};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, Socket, Type};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};

pub const PORT: u16 = 47630;
const MAGIC: &[u8] = b"UNBORDER1";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Beacon {
    pub id: DeviceId,
    pub name: String,
    /// Where this device accepts connections.
    pub port: u16,
    /// Asks everyone who hears this to answer right away.
    pub query: bool,
    /// Can be paired with. Otherwise only devices that already know it should care.
    pub open: bool,
}

pub fn listen() -> Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    // Other signed-in users may run their own copy on the same computer.
    socket.set_reuse_address(true)?;
    socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, PORT)).into())?;
    Ok(socket.into())
}

/// Blocks until a valid beacon arrives.
pub fn receive(socket: &UdpSocket) -> Result<(Beacon, IpAddr)> {
    let mut buf = [0; 512];
    loop {
        let (n, from) = match socket.recv_from(&mut buf) {
            Ok(received) => received,
            // Reported when an earlier broadcast could not be delivered, or a stray
            // packet is too long. Neither matters here.
            Err(e) if is_transient(&e) => continue,
            Err(e) => return Err(e.into()),
        };
        if let Some(beacon) = decode(&buf[..n]) {
            return Ok((beacon, from.ip()));
        }
    }
}

fn is_transient(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::*;
    const MESSAGE_TOO_LONG: i32 = 10040;
    matches!(e.kind(), ConnectionReset | Interrupted) || e.raw_os_error() == Some(MESSAGE_TOO_LONG)
}

fn encode(beacon: &Beacon) -> Vec<u8> {
    let mut packet = MAGIC.to_vec();
    postcard::to_io(beacon, &mut packet).expect("writing to memory");
    packet
}

fn decode(packet: &[u8]) -> Option<Beacon> {
    let mut beacon: Beacon = postcard::from_bytes(packet.strip_prefix(MAGIC)?).ok()?;
    beacon.name = clean_name(&beacon.name);
    Some(beacon)
}

/// Sends on every network adapter. A plain broadcast leaves through only one of them, which
/// is often a virtual adapter rather than the real network.
pub fn announce(beacon: &Beacon) {
    let packet = encode(beacon);
    for interface in if_addrs::get_if_addrs().unwrap_or_default() {
        let if_addrs::IfAddr::V4(v4) = interface.addr else {
            continue;
        };
        if v4.ip.is_loopback() {
            continue;
        }
        let broadcast = v4.broadcast.unwrap_or(Ipv4Addr::BROADCAST);
        // An adapter may be down or have no route; the others still work.
        let _ = UdpSocket::bind(SocketAddrV4::new(v4.ip, 0)).and_then(|socket| {
            socket.set_broadcast(true)?;
            socket.send_to(&packet, SocketAddrV4::new(broadcast, PORT))
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn beacons_round_trip_and_junk_is_ignored() {
        let beacon = Beacon {
            id: DeviceId([7; 32]),
            name: "Desk".into(),
            port: 1234,
            query: true,
            open: true,
        };
        let packet = encode(&beacon);
        assert_eq!(decode(&packet), Some(beacon));
        assert!(packet.len() < 512);
        assert_eq!(decode(b"hello"), None);
        assert_eq!(decode(&packet[..20]), None);
    }
}
