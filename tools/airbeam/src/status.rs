//! `airbeam status`.

use crate::{mdns, net, pairing, proc};
use anyhow::Result;
use serde::Serialize;
use std::net::{Ipv4Addr, Ipv6Addr, TcpListener};

#[derive(Debug, Serialize)]
pub struct Report {
    pub version: &'static str,
    pub lan_ip: String,
    pub pairing: Pairing,
    pub services: Vec<Service>,
    pub avahi_daemon: bool,
    pub missing_tools: Vec<&'static str>,
    pub rsa_key: bool,
    pub firewall_enabled: bool,
    pub peers: Vec<mdns::Peer>,
}

#[derive(Debug, Serialize)]
pub struct Pairing {
    pub paired: bool,
    pub fingerprint: Option<String>,
    pub path: String,
}

#[derive(Debug, Serialize)]
pub struct Service {
    pub name: &'static str,
    pub port: u16,
    /// Something is listening on the port; it is not verified to be airbeam.
    pub listening: bool,
}

/// Probes by trying to bind, which sends nothing to whatever may be there.
fn in_use(port: u16) -> bool {
    let busy = |r: std::io::Result<TcpListener>| matches!(r, Err(e) if e.kind() == std::io::ErrorKind::AddrInUse);
    busy(TcpListener::bind((Ipv6Addr::UNSPECIFIED, port))) || busy(TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)))
}

pub async fn collect() -> Result<Report> {
    let path = pairing::key_path()?;
    let key = pairing::load(&path)?;
    let tools = ["avahi-publish-service", "avahi-browse", "pw-cat", "wl-copy", "wl-paste", "notify-send", "ffmpeg"];
    // Browsing fails when the daemon is unreachable.
    let browsed = mdns::browse().await;
    Ok(Report {
        version: env!("CARGO_PKG_VERSION"),
        lan_ip: net::lan_ip().to_string(),
        pairing: Pairing {
            paired: key.is_some(),
            fingerprint: key.as_ref().map(pairing::Key::fingerprint),
            path: path.display().to_string(),
        },
        services: [("airplay", 5000), ("camera", 5960), ("mesh", 5961)]
            .map(|(name, port)| Service { name, port, listening: in_use(port) })
            .into(),
        avahi_daemon: browsed.is_ok(),
        missing_tools: tools.into_iter().filter(|t| !proc::has_tool(t)).collect(),
        rsa_key: pairing::config_dir()?.join("airport.pem").exists(),
        firewall_enabled: std::fs::read_to_string("/etc/ufw/ufw.conf")
            .is_ok_and(|c| c.lines().any(|l| l.trim() == "ENABLED=yes")),
        peers: browsed.unwrap_or_default(),
    })
}

fn render(report: &Report) -> String {
    let mut out = format!("airbeam {} on {}\n", report.version, report.lan_ip);
    match &report.pairing.fingerprint {
        Some(f) => out.push_str(&format!("pairing   key {f} ({})\n", report.pairing.path)),
        None => out.push_str("pairing   not paired (run `airbeam pair`)\n"),
    }
    for s in &report.services {
        let state = if s.listening { "listening" } else { "stopped" };
        out.push_str(&format!("{:<9} port {} {state}\n", s.name, s.port));
    }
    let avahi = if report.avahi_daemon { "reachable" } else { "UNREACHABLE" };
    out.push_str(&format!("avahi     {avahi}\n"));
    let missing = if report.missing_tools.is_empty() { "all found".into() } else { format!("missing {}", report.missing_tools.join(", ")) };
    out.push_str(&format!("tools     {missing}\n"));
    let rsa = if report.rsa_key { "loaded from config" } else { "none (no Apple authentication/encryption)" };
    out.push_str(&format!("rsa key   {rsa}\n"));
    if report.firewall_enabled {
        out.push_str("firewall  ufw is enabled; other devices need the rules in the README\n");
    }
    if report.peers.is_empty() {
        out.push_str("peers     none visible\n");
    }
    for p in &report.peers {
        out.push_str(&format!("peer      {:?} at {}\n", p.name, p.addr));
    }
    out
}

pub fn run(json: bool) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let report = runtime.block_on(collect())?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render(&report));
    }
    Ok(())
}
