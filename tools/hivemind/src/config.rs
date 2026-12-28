//! Configuration loaded from `~/.config/hivemind/config.toml`.
//!
//! Every field has a hardware-agnostic default, so the file is optional.

use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Where routed MoE expert tensors are placed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExpertPlacement {
    /// `cpu` when running alone, `overflow` when remote peers take part.
    #[default]
    Auto,
    /// Keep all routed experts on the CPU whenever the weights do not fit.
    Cpu,
    /// Keep as many experts on each device as it can hold.
    Overflow,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub discovery_port: u16,
    pub multicast_addr: Ipv4Addr,
    pub beacon_interval_ms: u64,
    pub peer_ttl_secs: u64,
    pub rpc_port: u16,
    /// Address `rpc-server` binds to. Defaults to the first private LAN address.
    pub rpc_bind: Option<IpAddr>,
    pub proxy_port: u16,
    /// Backend used by `serve` when no `--model` is given.
    pub upstream_url: String,
    pub llama_server: Option<PathBuf>,
    pub rpc_server: Option<PathBuf>,
    pub model: Option<PathBuf>,
    pub ctx: u32,
    pub vram_reserve_mb: u64,
    pub compute_reserve_mb: u64,
    /// KV cache type passed to llama.cpp (`f16`, `q8_0`, `q4_0`).
    pub cache_type: String,
    pub expert_placement: ExpertPlacement,
    pub use_cpu_peers: bool,
    /// If non-empty, only peers at these IP addresses are used.
    pub allowed_peers: Vec<IpAddr>,
    /// Restart the managed backend when a new peer appears.
    pub replan_on_join: bool,
    /// Capacity assumed for a manual `--rpc-nodes` entry with no size and no beacon.
    pub default_peer_vram_mb: u64,
    pub avahi: bool,
    pub extra_server_args: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            discovery_port: 49152,
            multicast_addr: Ipv4Addr::new(239, 255, 72, 77),
            beacon_interval_ms: 2000,
            peer_ttl_secs: 8,
            rpc_port: 50052,
            rpc_bind: None,
            proxy_port: 8090,
            upstream_url: "http://127.0.0.1:8080".into(),
            llama_server: None,
            rpc_server: None,
            model: None,
            ctx: 32768,
            vram_reserve_mb: 768,
            compute_reserve_mb: 512,
            cache_type: "f16".into(),
            expert_placement: ExpertPlacement::Auto,
            use_cpu_peers: false,
            allowed_peers: Vec::new(),
            replan_on_join: false,
            default_peer_vram_mb: 8192,
            avahi: true,
            extra_server_args: Vec::new(),
        }
    }
}

impl Config {
    /// `$XDG_CONFIG_HOME/hivemind/config.toml`, falling back to `~/.config`.
    pub fn default_path() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| home_dir().map(|h| h.join(".config")))?;
        Some(base.join("hivemind/config.toml"))
    }

    /// Loads an explicit path (which must exist) or the default path (which may not).
    pub fn load(explicit: Option<&Path>) -> Result<Self> {
        let path = match explicit {
            Some(p) => p.to_path_buf(),
            None => match Self::default_path() {
                Some(p) if p.exists() => p,
                _ => return Ok(Self::default()),
            },
        };
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading config {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("parsing config {}", path.display()))
    }
}

pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// Finds an executable: the explicit override, then `PATH`, then `~/.local/bin`.
pub fn find_binary(name: &str, explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return is_executable(p).then(|| p.to_path_buf());
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(home_dir().map(|h| h.join(".local/bin")))
        .map(|dir| dir.join(name))
        .find(|p| is_executable(p))
}

fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.metadata()
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_config_keeps_defaults() {
        let c: Config = toml::from_str("ctx = 4096\nexpert_placement = \"overflow\"").unwrap();
        assert_eq!(c.ctx, 4096);
        assert_eq!(c.expert_placement, ExpertPlacement::Overflow);
        assert_eq!(c.discovery_port, 49152);
    }

    #[test]
    fn unknown_keys_are_rejected() {
        assert!(toml::from_str::<Config>("ctxx = 1").is_err());
    }
}
