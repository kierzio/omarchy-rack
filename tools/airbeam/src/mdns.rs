//! mDNS publication and discovery through the Avahi command-line tools.

use crate::proc::ChildGuard;
use anyhow::{bail, Context, Result};
use std::net::{IpAddr, SocketAddr};
use std::process::{Command, Stdio};
use std::time::Duration;

pub const RAOP: &str = "_raop._tcp";
pub const AIRPLAY: &str = "_airplay._tcp";
pub const AIRBEAM: &str = "_airbeam._tcp";

/// A published service. Dropping it withdraws the record.
#[derive(Debug)]
pub struct Registration {
    child: ChildGuard,
}

impl Registration {
    pub fn publish(name: &str, service: &str, port: u16, txt: &[String]) -> Result<Self> {
        let mut command = Command::new("avahi-publish-service");
        command
            .args(publish_args(name, service, port, txt))
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        let mut child = ChildGuard::spawn(&mut command)
            .context("starting avahi-publish-service (is avahi installed?)")?;
        // It exits at once if the daemon is unreachable.
        std::thread::sleep(Duration::from_millis(150));
        if !child.is_running() {
            bail!("avahi-publish-service exited; is avahi-daemon running?");
        }
        Ok(Self { child })
    }

    pub fn pid(&self) -> u32 {
        self.child.0.id()
    }
}

fn publish_args(name: &str, service: &str, port: u16, txt: &[String]) -> Vec<String> {
    let mut args = vec!["--".into(), name.into(), service.into(), port.to_string()];
    args.extend_from_slice(txt);
    args
}

/// RAOP instance names are `<device id>@<name>`.
pub fn raop_instance(device_id: [u8; 6], name: &str) -> String {
    format!("{}@{}", crate::pairing::hex(&device_id).to_uppercase(), name)
}

pub fn raop_txt(et: &str) -> Vec<String> {
    let mut txt: Vec<String> = [
        "txtvers=1", "cn=0,1", "da=true", "md=0,1,2", "pw=false", "sr=44100", "ss=16", "ch=2",
        "tp=UDP", "vn=65537", "vs=105.1", "am=AirBeam1,1",
    ]
    .map(String::from)
    .to_vec();
    txt.push(format!("et={et}"));
    txt
}

pub fn airplay_txt(device_id: [u8; 6]) -> Vec<String> {
    let mac: Vec<String> = device_id.iter().map(|b| format!("{b:02X}")).collect();
    vec![
        format!("deviceid={}", mac.join(":")),
        // Bit 9: audio. No video or AirPlay 2 pairing features are claimed.
        "features=0x200".into(),
        "model=AirBeam1,1".into(),
        "srcvers=105.1".into(),
        "flags=0x4".into(),
    ]
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Peer {
    pub name: String,
    pub host: String,
    pub addr: SocketAddr,
    pub txt: Vec<String>,
}

impl Peer {
    pub fn txt_value(&self, key: &str) -> Option<&str> {
        self.txt.iter().find_map(|t| t.strip_prefix(key)?.strip_prefix('='))
    }
}

/// Lists currently visible airbeam peers.
pub async fn browse() -> Result<Vec<Peer>> {
    let mut command = tokio::process::Command::new("avahi-browse");
    command
        .args(["--parsable", "--resolve", "--terminate", "--no-db-lookup", AIRBEAM])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(5), command.output())
        .await
        .context("avahi-browse timed out")?
        .context("running avahi-browse")?;
    if !output.status.success() {
        bail!("avahi-browse failed; is avahi-daemon running?");
    }
    Ok(parse_browse(&String::from_utf8_lossy(&output.stdout)))
}

/// Parses `avahi-browse --parsable --resolve` output, one entry per name, IPv4 preferred.
pub fn parse_browse(output: &str) -> Vec<Peer> {
    let mut peers: Vec<Peer> = Vec::new();
    for line in output.lines() {
        let f: Vec<&str> = line.splitn(10, ';').collect();
        if f.len() < 9 || f[0] != "=" {
            continue;
        }
        let (Ok(ip), Ok(port)) = (f[7].parse::<IpAddr>(), f[8].parse::<u16>()) else { continue };
        // Link-local IPv6 needs a scope id that avahi does not give us.
        if matches!(ip, IpAddr::V6(v6) if v6.segments()[0] & 0xffc0 == 0xfe80) {
            continue;
        }
        let peer = Peer {
            name: unescape(f[3]),
            host: f[6].to_string(),
            addr: SocketAddr::new(ip, port),
            txt: f.get(9).map(|t| split_txt(t)).unwrap_or_default(),
        };
        match peers.iter_mut().find(|p| p.name == peer.name) {
            Some(existing) => {
                let better = peer.addr.is_ipv4()
                    && (!existing.addr.is_ipv4() || existing.addr.ip().is_loopback());
                if better && !peer.addr.ip().is_loopback() {
                    *existing = peer;
                }
            }
            None => peers.push(peer),
        }
    }
    peers
}

/// Decodes avahi's `\DDD` and `\x` escapes.
fn unescape(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let digits = bytes.get(i + 1..i + 4).and_then(|d| std::str::from_utf8(d).ok());
            if let Some(value) = digits.and_then(|d| d.parse::<u8>().ok()) {
                out.push(value);
                i += 4;
            } else {
                out.push(bytes[i + 1]);
                i += 2;
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn split_txt(field: &str) -> Vec<String> {
    field
        .trim()
        .trim_matches('"')
        .split("\" \"")
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raop_records() {
        let txt = raop_txt("0,1");
        for want in ["cn=0,1", "da=true", "et=0,1", "md=0,1,2", "pw=false", "sr=44100", "ss=16", "ch=2", "tp=UDP", "vn=65537"] {
            assert!(txt.iter().any(|t| t == want), "missing {want}");
        }
        assert_eq!(raop_instance([2, 0xab, 0, 1, 2, 3], "Aurora"), "02AB00010203@Aurora");
    }

    #[test]
    fn publish_args_protect_dash_names() {
        let args = publish_args("-x", RAOP, 5000, &["a=1".into()]);
        assert_eq!(args, ["--", "-x", RAOP, "5000", "a=1"]);
    }

    #[test]
    fn parses_resolved_entries() {
        let out = "+;wlan0;IPv4;My\\032Mac;_airbeam._tcp;local\n\
            =;wlan0;IPv6;My\\032Mac;_airbeam._tcp;local;mac.local;fe80::1;5961;\"kf=aa\"\n\
            =;lo;IPv4;My\\032Mac;_airbeam._tcp;local;mac.local;127.0.0.1;5961;\"kf=aa\"\n\
            =;wlan0;IPv4;My\\032Mac;_airbeam._tcp;local;mac.local;192.168.1.9;5961;\"node=ff\" \"kf=aa\"\n";
        let peers = parse_browse(out);
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].name, "My Mac");
        assert_eq!(peers[0].addr.to_string(), "192.168.1.9:5961");
        assert_eq!(peers[0].txt_value("node"), Some("ff"));
        assert_eq!(peers[0].txt_value("kf"), Some("aa"));
        assert_eq!(peers[0].txt_value("k"), None);
    }
}
