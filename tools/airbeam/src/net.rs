//! Small host and network helpers.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use tokio::net::TcpListener;

/// The address used to reach the LAN. No packet is sent.
pub fn lan_ip() -> IpAddr {
    UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("192.0.2.1:9")?;
            s.local_addr()
        })
        .map(|a| a.ip())
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
}

pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "airbeam".into())
}

/// A stable, locally administered MAC-shaped identifier for this host and name.
pub fn device_id(name: &str) -> [u8; 6] {
    let machine = std::fs::read_to_string("/etc/machine-id").unwrap_or_else(|_| hostname());
    let hash = blake3::derive_key("airbeam 2026 device id v1", format!("{machine}\0{name}").as_bytes());
    let mut id = [0u8; 6];
    id.copy_from_slice(&hash[..6]);
    id[0] = (id[0] | 0x02) & !0x01;
    id
}

/// Listens dual-stack on all interfaces, falling back to IPv4 only.
pub async fn listen_all(port: u16) -> std::io::Result<TcpListener> {
    match TcpListener::bind(SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, port))).await {
        Ok(listener) => Ok(listener),
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => Err(e),
        Err(_) => TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).await,
    }
}

/// Converts IPv4-mapped IPv6 addresses to plain IPv4.
pub fn canonical(ip: IpAddr) -> IpAddr {
    ip.to_canonical()
}
