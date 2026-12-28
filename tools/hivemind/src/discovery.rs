//! LAN peer discovery: UDP beacons on port 49152 plus optional Avahi (mDNS).

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;

use crate::config::{Config, find_binary};

pub const API_VERSION: u32 = 1;
pub const SERVICE_TYPE: &str = "_hivemind._tcp";
const MAX_DATAGRAM: usize = 4096;
const MAX_PEERS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    Cuda,
    Metal,
    Cpu,
}

impl Backend {
    pub fn as_str(self) -> &'static str {
        match self {
            Backend::Cuda => "cuda",
            Backend::Metal => "metal",
            Backend::Cpu => "cpu",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "cuda" => Some(Backend::Cuda),
            "metal" => Some(Backend::Metal),
            "cpu" => Some(Backend::Cpu),
            _ => None,
        }
    }
}

/// What a worker advertises. `rpc_port == 0` means no RPC server is running.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Beacon {
    pub node_id: String,
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub backend: Backend,
    /// Accelerator memory currently available to a model.
    pub vram_bytes: u64,
    pub ram_bytes: u64,
    pub rpc_port: u16,
    pub api_version: u32,
    pub timestamp: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "msg", rename_all = "lowercase")]
pub enum Message {
    Beacon(Beacon),
    /// Ask workers to reply immediately.
    Probe {
        api_version: u32,
    },
    /// A worker is shutting down.
    Goodbye {
        node_id: String,
    },
}

impl Message {
    pub fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() > MAX_DATAGRAM {
            return None;
        }
        let msg: Self = serde_json::from_slice(data).ok()?;
        match &msg {
            Message::Beacon(b)
                if b.api_version != API_VERSION
                    || b.node_id.is_empty()
                    || b.node_id.len() > 128 =>
            {
                None
            }
            _ => Some(msg),
        }
    }
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Udp,
    Mdns,
}

#[derive(Debug, Clone, Serialize)]
pub struct Peer {
    #[serde(flatten)]
    pub beacon: Beacon,
    /// Taken from the packet source, never from the payload.
    pub address: IpAddr,
    pub source: Source,
    #[serde(skip)]
    pub last_seen: Instant,
}

impl Peer {
    pub fn rpc_endpoint(&self) -> Option<String> {
        (self.beacon.rpc_port != 0)
            .then(|| SocketAddr::new(self.address, self.beacon.rpc_port).to_string())
    }
}

/// Peers keyed by node id, expired by local receive time (remote clocks are ignored).
#[derive(Debug)]
pub struct PeerTable {
    ttl: Duration,
    self_id: String,
    peers: BTreeMap<String, Peer>,
}

impl PeerTable {
    pub fn new(ttl: Duration, self_id: impl Into<String>) -> Self {
        Self {
            ttl,
            self_id: self_id.into(),
            peers: BTreeMap::new(),
        }
    }

    pub fn observe(&mut self, beacon: Beacon, address: IpAddr, source: Source, now: Instant) {
        if beacon.node_id == self.self_id {
            return;
        }
        if let Some(old) = self.peers.get(&beacon.node_id) {
            // A live UDP entry is fresher than a cached mDNS record.
            if source == Source::Mdns && old.source == Source::Udp && now - old.last_seen < self.ttl
            {
                return;
            }
        } else if self.peers.len() >= MAX_PEERS {
            return;
        }
        self.peers.insert(
            beacon.node_id.clone(),
            Peer {
                beacon,
                address,
                source,
                last_seen: now,
            },
        );
    }

    pub fn remove(&mut self, node_id: &str) {
        self.peers.remove(node_id);
    }

    /// Removes and returns peers not heard from within the TTL.
    pub fn expire(&mut self, now: Instant) -> Vec<Peer> {
        let ttl = self.ttl;
        let dead: Vec<String> = self
            .peers
            .iter()
            .filter(|(_, p)| now.saturating_duration_since(p.last_seen) > ttl)
            .map(|(id, _)| id.clone())
            .collect();
        dead.iter().filter_map(|id| self.peers.remove(id)).collect()
    }

    pub fn snapshot(&self) -> Vec<Peer> {
        self.peers.values().cloned().collect()
    }
}

pub type SharedPeers = Arc<Mutex<PeerTable>>;

pub fn shared_table(config: &Config, self_id: &str) -> SharedPeers {
    Arc::new(Mutex::new(PeerTable::new(
        Duration::from_secs(config.peer_ttl_secs),
        self_id,
    )))
}

/// Locks the table, tolerating a poisoned mutex.
pub fn lock(peers: &SharedPeers) -> std::sync::MutexGuard<'_, PeerTable> {
    peers.lock().unwrap_or_else(|e| e.into_inner())
}

/// A shared, broadcast-capable listener so `scan`, `worker` and `serve` coexist.
pub fn bind_listener(port: u16, multicast: Ipv4Addr) -> Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    socket.set_reuse_port(true)?;
    socket.set_broadcast(true)?;
    socket.set_nonblocking(true)?;
    socket
        .bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)).into())
        .with_context(|| format!("binding UDP port {port}"))?;
    if multicast.is_multicast() {
        for ip in local_ipv4s() {
            // Interfaces without multicast support are skipped.
            let _ = socket.join_multicast_v4(&multicast, &ip);
        }
    }
    Ok(UdpSocket::from_std(socket.into())?)
}

fn local_ipv4s() -> Vec<Ipv4Addr> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.addr {
            if_addrs::IfAddr::V4(v4) if !v4.ip.is_loopback() => Some(v4.ip),
            _ => None,
        })
        .collect()
}

/// Sends a message to the multicast group and every LAN broadcast address.
pub async fn broadcast(socket: &UdpSocket, msg: &Message, config: &Config) {
    let port = config.discovery_port;
    let data = msg.encode();
    let mut targets = vec![Ipv4Addr::BROADCAST];
    let interfaces = if_addrs::get_if_addrs().unwrap_or_default();
    for interface in interfaces {
        // Container and VM bridges are not the LAN.
        if ["docker", "br-", "veth", "virbr"]
            .iter()
            .any(|p| interface.name.starts_with(p))
        {
            continue;
        }
        if let if_addrs::IfAddr::V4(v4) = interface.addr
            && !v4.ip.is_loopback()
            && let Some(b) = v4.broadcast
        {
            targets.push(b);
        }
    }
    if config.multicast_addr.is_multicast() {
        targets.push(config.multicast_addr);
    }
    for ip in targets {
        // Individual targets may be unroutable; the others still go out.
        let _ = socket.send_to(&data, SocketAddrV4::new(ip, port)).await;
    }
}

/// Receives one datagram and applies it to the table.
pub async fn receive_into(socket: &UdpSocket, peers: &SharedPeers) -> std::io::Result<()> {
    let mut buf = [0u8; MAX_DATAGRAM + 1];
    let (n, from) = socket.recv_from(&mut buf).await?;
    match Message::decode(&buf[..n]) {
        Some(Message::Beacon(b)) => lock(peers).observe(b, from.ip(), Source::Udp, Instant::now()),
        Some(Message::Goodbye { node_id }) => {
            let mut table = lock(peers);
            // Only the host that advertised a node may retire it.
            if table
                .peers
                .get(&node_id)
                .is_some_and(|p| p.address == from.ip())
            {
                table.remove(&node_id);
            }
        }
        _ => {}
    }
    Ok(())
}

/// Keeps the table up to date until the task is dropped.
pub async fn run_listener(config: Config, peers: SharedPeers) -> Result<()> {
    let listener = bind_listener(config.discovery_port, config.multicast_addr)?;
    let prober = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    prober.set_broadcast(true)?;
    let mut tick = tokio::time::interval(Duration::from_millis(config.beacon_interval_ms.max(250)));
    loop {
        tokio::select! {
            r = receive_into(&listener, &peers) => r?,
            r = receive_into(&prober, &peers) => r?,
            _ = tick.tick() => {
                broadcast(&prober, &Message::Probe { api_version: API_VERSION }, &config).await;
            }
        }
    }
}

/// One-shot discovery over UDP and, if available, Avahi.
pub async fn scan(config: &Config, self_id: &str, timeout: Duration) -> Result<Vec<Peer>> {
    let peers = shared_table(config, self_id);
    let listener = bind_listener(config.discovery_port, config.multicast_addr)?;
    let prober = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    prober.set_broadcast(true)?;
    let probe = Message::Probe {
        api_version: API_VERSION,
    };
    let udp = async {
        broadcast(&prober, &probe, config).await;
        let mut resend = tokio::time::interval(Duration::from_millis(500));
        loop {
            tokio::select! {
                r = receive_into(&listener, &peers) => if r.is_err() { break },
                r = receive_into(&prober, &peers) => if r.is_err() { break },
                _ = resend.tick() => broadcast(&prober, &probe, config).await,
            }
        }
    };
    let mdns = async {
        if config.avahi {
            avahi_browse(timeout).await
        } else {
            Vec::new()
        }
    };
    let (_, found) = tokio::join!(tokio::time::timeout(timeout, udp), mdns);
    let mut table = lock(&peers);
    for (beacon, address) in found {
        table.observe(beacon, address, Source::Mdns, Instant::now());
    }
    Ok(table.snapshot())
}

/// Runs `avahi-browse`; returns nothing if it is missing, fails or times out.
async fn avahi_browse(timeout: Duration) -> Vec<(Beacon, IpAddr)> {
    let Some(bin) = find_binary("avahi-browse", None) else {
        return Vec::new();
    };
    let child = tokio::process::Command::new(bin)
        .args(["-r", "-t", "-p", SERVICE_TYPE])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(timeout, child).await {
        Ok(Ok(out)) => parse_avahi(&String::from_utf8_lossy(&out.stdout)),
        _ => Vec::new(),
    }
}

/// TXT records published by a worker.
pub fn txt_records(b: &Beacon) -> Vec<String> {
    vec![
        format!("node_id={}", b.node_id),
        format!("hostname={}", b.hostname),
        format!("os={}", b.os),
        format!("arch={}", b.arch),
        format!("backend={}", b.backend.as_str()),
        format!("vram_bytes={}", b.vram_bytes),
        format!("ram_bytes={}", b.ram_bytes),
        format!("rpc_port={}", b.rpc_port),
        format!("api_version={}", b.api_version),
        format!("timestamp={}", b.timestamp),
    ]
}

/// Parses resolved (`=`) lines of `avahi-browse -r -t -p`.
pub fn parse_avahi(output: &str) -> Vec<(Beacon, IpAddr)> {
    output
        .lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.splitn(10, ';').collect();
            if f.len() < 10 || f[0] != "=" || f[2] != "IPv4" {
                return None;
            }
            let address: IpAddr = f[7].parse().ok()?;
            let txt: BTreeMap<&str, &str> = f[9]
                .split("\" \"")
                .filter_map(|kv| kv.trim_matches('"').split_once('='))
                .collect();
            let beacon = Beacon {
                node_id: txt.get("node_id")?.to_string(),
                hostname: txt.get("hostname")?.to_string(),
                os: txt.get("os")?.to_string(),
                arch: txt.get("arch")?.to_string(),
                backend: Backend::parse(txt.get("backend")?)?,
                vram_bytes: txt.get("vram_bytes")?.parse().ok()?,
                ram_bytes: txt.get("ram_bytes")?.parse().ok()?,
                rpc_port: txt.get("rpc_port")?.parse().ok()?,
                api_version: txt.get("api_version")?.parse().ok()?,
                timestamp: txt.get("timestamp")?.parse().ok()?,
            };
            (beacon.api_version == API_VERSION).then_some((beacon, address))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn beacon(id: &str) -> Beacon {
        Beacon {
            node_id: id.into(),
            hostname: "mbp".into(),
            os: "macos".into(),
            arch: "aarch64".into(),
            backend: Backend::Metal,
            vram_bytes: 24 << 30,
            ram_bytes: 32 << 30,
            rpc_port: 50052,
            api_version: API_VERSION,
            timestamp: 1,
        }
    }

    #[test]
    fn beacon_round_trips_with_expected_fields() {
        let msg = Message::Beacon(beacon("a"));
        let data = msg.encode();
        let json: serde_json::Value = serde_json::from_slice(&data).unwrap();
        for key in [
            "node_id",
            "hostname",
            "os",
            "arch",
            "backend",
            "vram_bytes",
            "ram_bytes",
            "rpc_port",
            "api_version",
            "timestamp",
        ] {
            assert!(json.get(key).is_some(), "missing {key}");
        }
        assert_eq!(json["backend"], "metal");
        assert_eq!(Message::decode(&data), Some(msg));
    }

    #[test]
    fn hostile_datagrams_are_ignored() {
        assert_eq!(Message::decode(b"garbage"), None);
        assert_eq!(Message::decode(&vec![b' '; MAX_DATAGRAM + 1]), None);
        let mut b = beacon("a");
        b.api_version = 99;
        assert_eq!(Message::decode(&Message::Beacon(b).encode()), None);
    }

    #[test]
    fn peers_expire_after_ttl_and_can_return() {
        let ip: IpAddr = "192.168.1.9".parse().unwrap();
        let t0 = Instant::now();
        let mut table = PeerTable::new(Duration::from_secs(8), "me");
        table.observe(beacon("mac"), ip, Source::Udp, t0);
        table.observe(beacon("me"), ip, Source::Udp, t0);
        assert_eq!(table.snapshot().len(), 1);
        assert!(table.expire(t0 + Duration::from_secs(8)).is_empty());
        let gone = table.expire(t0 + Duration::from_secs(9));
        assert_eq!(gone[0].beacon.node_id, "mac");
        assert!(table.snapshot().is_empty());
        table.observe(beacon("mac"), ip, Source::Udp, t0 + Duration::from_secs(60));
        assert_eq!(
            table.snapshot()[0].rpc_endpoint().as_deref(),
            Some("192.168.1.9:50052")
        );
    }

    #[test]
    fn mdns_does_not_override_live_udp() {
        let t0 = Instant::now();
        let mut table = PeerTable::new(Duration::from_secs(8), "me");
        table.observe(beacon("a"), "10.0.0.1".parse().unwrap(), Source::Udp, t0);
        table.observe(beacon("a"), "10.0.0.2".parse().unwrap(), Source::Mdns, t0);
        assert_eq!(table.snapshot()[0].address.to_string(), "10.0.0.1");
    }

    #[test]
    fn avahi_output_parses() {
        let txt: Vec<String> = txt_records(&beacon("mac"))
            .iter()
            .map(|t| format!("\"{t}\""))
            .collect();
        let out = format!(
            "+;wlan0;IPv4;hivemind\\032mbp;_hivemind._tcp;local\n=;wlan0;IPv4;hivemind\\032mbp;_hivemind._tcp;local;mbp.local;192.168.1.9;50052;{}\n",
            txt.join(" ")
        );
        assert_eq!(
            parse_avahi(&out),
            vec![(beacon("mac"), "192.168.1.9".parse().unwrap())]
        );
    }

    #[tokio::test]
    async fn beacon_and_goodbye_over_loopback() {
        let rx = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let tx = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peers: SharedPeers = Arc::new(Mutex::new(PeerTable::new(Duration::from_secs(8), "me")));
        let to = rx.local_addr().unwrap();
        tx.send_to(&Message::Beacon(beacon("a")).encode(), to)
            .await
            .unwrap();
        receive_into(&rx, &peers).await.unwrap();
        assert_eq!(lock(&peers).snapshot().len(), 1);
        tx.send_to(
            &Message::Goodbye {
                node_id: "a".into(),
            }
            .encode(),
            to,
        )
        .await
        .unwrap();
        receive_into(&rx, &peers).await.unwrap();
        assert!(lock(&peers).snapshot().is_empty());
    }
}
