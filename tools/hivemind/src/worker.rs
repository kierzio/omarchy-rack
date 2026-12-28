//! Local capacity detection and the `hivemind worker` daemon.

use std::ffi::{CStr, c_char, c_uint, c_void};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::net::{IpAddr, Ipv4Addr, UdpSocket as StdUdpSocket};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use libloading::{Library, Symbol};
use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;
use tokio::process::{Child, Command};

use crate::config::{Config, find_binary};
use crate::discovery::{
    API_VERSION, Backend, Beacon, Message, SERVICE_TYPE, bind_listener, broadcast, txt_records,
    unix_now,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gpu {
    pub name: String,
    pub total_bytes: u64,
    pub free_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Capacity {
    pub node_id: String,
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub backend: Backend,
    pub gpus: Vec<Gpu>,
    pub ram_bytes: u64,
    pub ram_available_bytes: u64,
}

impl Capacity {
    pub fn vram_free(&self) -> u64 {
        self.gpus.iter().map(|g| g.free_bytes).sum()
    }

    pub fn beacon(&self, rpc_port: u16) -> Beacon {
        Beacon {
            node_id: self.node_id.clone(),
            hostname: self.hostname.clone(),
            os: self.os.clone(),
            arch: self.arch.clone(),
            backend: self.backend,
            vram_bytes: self.vram_free(),
            ram_bytes: self.ram_bytes,
            rpc_port,
            api_version: API_VERSION,
            timestamp: unix_now(),
        }
    }
}

#[repr(C)]
#[derive(Default)]
struct NvmlMemory {
    total: u64,
    free: u64,
    used: u64,
}

/// Queries NVIDIA GPUs through `libnvidia-ml.so.1`, loaded at runtime.
pub fn nvml_gpus() -> Result<Vec<Gpu>> {
    type Handle = *mut c_void;
    type Init = unsafe extern "C" fn() -> i32;
    type Count = unsafe extern "C" fn(*mut c_uint) -> i32;
    type ByIndex = unsafe extern "C" fn(c_uint, *mut Handle) -> i32;
    type Memory = unsafe extern "C" fn(Handle, *mut NvmlMemory) -> i32;
    type Name = unsafe extern "C" fn(Handle, *mut c_char, c_uint) -> i32;

    // SAFETY: the signatures match the documented NVML C ABI, every out-pointer
    // refers to a live local, and the library outlives all symbols.
    unsafe {
        let lib = Library::new("libnvidia-ml.so.1").context("NVML not available")?;
        let init: Symbol<Init> = lib.get(b"nvmlInit_v2\0")?;
        let shutdown: Symbol<Init> = lib.get(b"nvmlShutdown\0")?;
        let count: Symbol<Count> = lib.get(b"nvmlDeviceGetCount_v2\0")?;
        let by_index: Symbol<ByIndex> = lib.get(b"nvmlDeviceGetHandleByIndex_v2\0")?;
        let memory: Symbol<Memory> = lib.get(b"nvmlDeviceGetMemoryInfo\0")?;
        let name: Symbol<Name> = lib.get(b"nvmlDeviceGetName\0")?;
        if init() != 0 {
            bail!("nvmlInit failed");
        }
        let mut gpus = Vec::new();
        let mut n = 0;
        if count(&mut n) == 0 {
            for i in 0..n {
                let mut handle: Handle = std::ptr::null_mut();
                let mut mem = NvmlMemory::default();
                if by_index(i, &mut handle) != 0 || memory(handle, &mut mem) != 0 {
                    continue;
                }
                let mut buf = [0 as c_char; 96];
                let label = if name(handle, buf.as_mut_ptr(), buf.len() as c_uint) == 0 {
                    CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
                } else {
                    format!("NVIDIA GPU {i}")
                };
                gpus.push(Gpu {
                    name: label,
                    total_bytes: mem.total,
                    free_bytes: mem.free,
                });
            }
        }
        shutdown();
        Ok(gpus)
    }
}

/// `(MemTotal, MemAvailable)` in bytes from `/proc/meminfo` text.
pub fn parse_meminfo(text: &str) -> Option<(u64, u64)> {
    let field = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key))?
            .split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()
            .map(|kb| kb * 1024)
    };
    Some((field("MemTotal:")?, field("MemAvailable:")?))
}

/// The share of unified memory Metal lets the GPU wire by default.
pub fn metal_budget(memsize: u64) -> u64 {
    if memsize >= 36 << 30 {
        memsize / 4 * 3
    } else {
        memsize / 3 * 2
    }
}

/// Free plus reclaimable bytes from `vm_stat` output.
pub fn parse_vm_stat(text: &str) -> Option<u64> {
    let page: u64 = text
        .split_once("page size of ")?
        .1
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    let pages: u64 = ["Pages free:", "Pages inactive:", "Pages speculative:"]
        .iter()
        .filter_map(|key| {
            let line = text.lines().find_map(|l| l.strip_prefix(key))?;
            line.trim().trim_end_matches('.').parse::<u64>().ok()
        })
        .sum();
    (pages > 0).then_some(pages * page)
}

fn command_output(bin: &str, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(bin).args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is valid for its full length.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return "unknown".into();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

fn fnv1a(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf29ce484222325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
    })
}

/// Stable per machine, without exposing the raw machine id on the network.
pub fn node_id(hostname: &str) -> String {
    let seed = std::fs::read_to_string("/etc/machine-id")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            cfg!(target_os = "macos")
                .then(|| command_output("sysctl", &["-n", "kern.uuid"]))
                .flatten()
        })
        .unwrap_or_else(|| {
            let mut h = RandomState::new().build_hasher();
            h.write_u64(unix_now());
            h.finish().to_string()
        });
    format!(
        "{:016x}",
        fnv1a(format!("hivemind:{}:{hostname}", seed.trim()).as_bytes())
    )
}

/// Detects GPUs and memory on this machine.
pub fn detect() -> Capacity {
    let host = hostname();
    let (mut ram, mut available) = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|t| parse_meminfo(&t))
        .unwrap_or((0, 0));
    let mut backend = Backend::Cpu;
    let mut gpus = Vec::new();

    if cfg!(target_os = "macos") {
        ram = command_output("sysctl", &["-n", "hw.memsize"])
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        available = command_output("vm_stat", &[])
            .and_then(|t| parse_vm_stat(&t))
            .unwrap_or(ram / 2);
        if cfg!(target_arch = "aarch64") && ram > 0 {
            backend = Backend::Metal;
            let total = metal_budget(ram);
            gpus.push(Gpu {
                name: command_output("sysctl", &["-n", "machdep.cpu.brand_string"])
                    .unwrap_or_else(|| "Apple Silicon".into()),
                total_bytes: total,
                free_bytes: total.min(available),
            });
        }
    } else if let Ok(found) = nvml_gpus()
        && !found.is_empty()
    {
        backend = Backend::Cuda;
        gpus = found;
    }

    Capacity {
        node_id: node_id(&host),
        hostname: host,
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
        backend,
        gpus,
        ram_bytes: ram,
        ram_available_bytes: available,
    }
}

/// True for loopback, RFC 1918, link-local, CGNAT and IPv6 unique-local addresses.
pub fn is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || (a == 100 && (64..128).contains(&b))
        }
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

/// The address of the interface holding the default route (no packet is sent).
pub fn lan_address() -> Option<Ipv4Addr> {
    let socket = StdUdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if is_private(ip.into()) => Some(ip),
        _ => None,
    }
}

/// Makes the child die with us, even if we are killed outright.
pub fn die_with_parent(cmd: &mut Command) {
    cmd.kill_on_drop(true);
    #[cfg(target_os = "linux")]
    // SAFETY: prctl is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
}

fn spawn_rpc(bin: &Path, host: IpAddr, port: u16) -> Result<Child> {
    let mut cmd = Command::new(bin);
    cmd.args(["-H", &host.to_string(), "-p", &port.to_string()])
        .stdin(Stdio::null());
    die_with_parent(&mut cmd);
    cmd.spawn()
        .with_context(|| format!("starting {}", bin.display()))
}

fn publish_avahi(beacon: &Beacon) -> Option<Child> {
    let bin = find_binary("avahi-publish-service", None)?;
    let mut cmd = Command::new(bin);
    cmd.arg(format!("hivemind {}", beacon.hostname))
        .arg(SERVICE_TYPE)
        .arg(beacon.rpc_port.to_string())
        .args(txt_records(beacon))
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    die_with_parent(&mut cmd);
    cmd.spawn().ok()
}

/// Resolves when SIGINT or SIGTERM arrives.
pub async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::terminate()) {
        Ok(mut term) => tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        },
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

fn find_rpc_server(config: &Config) -> Option<PathBuf> {
    let explicit = config.rpc_server.as_deref();
    find_binary("rpc-server", explicit).or_else(|| find_binary("ggml-rpc-server", explicit))
}

/// Supervises `rpc-server` and advertises this node until signalled.
pub async fn run(config: Config, port: u16) -> Result<()> {
    if port == 0 {
        bail!("worker port must not be 0");
    }
    let capacity = detect();
    let bind = match config.rpc_bind {
        Some(ip) => ip,
        None => lan_address()
            .map(IpAddr::V4)
            .context("no private LAN address found; set rpc_bind in the config to choose one")?,
    };
    let binary = find_rpc_server(&config);
    eprintln!(
        "hivemind worker {} ({}, {}, {} MiB accelerator free)",
        capacity.node_id,
        capacity.hostname,
        capacity.backend.as_str(),
        capacity.vram_free() >> 20
    );
    match &binary {
        Some(b) => {
            eprintln!("rpc-server: {} on {bind}:{port}", b.display());
            eprintln!(
                "WARNING: rpc-server has no authentication or encryption. Use it only on a network you trust."
            );
            if !is_private(bind) {
                eprintln!(
                    "WARNING: {bind} is not a private address; anyone who can reach it can use this machine."
                );
            }
        }
        None => eprintln!(
            "WARNING: rpc-server not found; announcing without compute. Build llama.cpp with -DGGML_RPC=ON."
        ),
    }

    let listener = bind_listener(config.discovery_port, config.multicast_addr)?;
    let sender = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    sender.set_broadcast(true)?;

    let mut child: Option<Child> = None;
    let mut restart_at = Instant::now();
    let mut failures = 0u32;
    let mut avahi: Option<Child> = None;
    let mut advertised_port = None;
    let mut free = capacity.clone();
    let mut tick = tokio::time::interval(Duration::from_millis(config.beacon_interval_ms.max(250)));
    let mut buf = [0u8; 4096];
    let stop = shutdown_signal();
    tokio::pin!(stop);

    loop {
        tokio::select! {
            _ = &mut stop => break,
            _ = tick.tick() => {
                if let Some(c) = &mut child
                    && let Some(status) = c.try_wait()?
                {
                    failures += 1;
                    let delay = Duration::from_secs(1 << failures.min(5));
                    eprintln!("rpc-server exited ({status}); retrying in {}s", delay.as_secs());
                    child = None;
                    restart_at = Instant::now() + delay;
                }
                if child.is_none() && Instant::now() >= restart_at && let Some(bin) = &binary {
                    match spawn_rpc(bin, bind, port) {
                        Ok(c) => child = Some(c),
                        Err(e) => {
                            eprintln!("{e:#}");
                            restart_at = Instant::now() + Duration::from_secs(30);
                        }
                    }
                }
                // NVML and vm_stat block briefly, so query them off the runtime.
                free = tokio::task::spawn_blocking(detect).await?;
                let rpc_port = if child.is_some() { port } else { 0 };
                let beacon = free.beacon(rpc_port);
                if config.avahi && advertised_port != Some(rpc_port) {
                    // mDNS records are static, so republish only when the port changes.
                    avahi = publish_avahi(&beacon);
                    advertised_port = Some(rpc_port);
                }
                broadcast(&sender, &Message::Beacon(beacon), &config).await;
            }
            received = listener.recv_from(&mut buf) => {
                let (n, from) = received?;
                if matches!(Message::decode(&buf[..n]), Some(Message::Probe { .. })) && is_private(from.ip()) {
                    let rpc_port = if child.is_some() { port } else { 0 };
                    let _ = sender.send_to(&Message::Beacon(free.beacon(rpc_port)).encode(), from).await;
                }
            }
        }
    }

    broadcast(
        &sender,
        &Message::Goodbye {
            node_id: capacity.node_id,
        },
        &config,
    )
    .await;
    drop(avahi);
    if let Some(mut c) = child {
        let _ = c.kill().await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meminfo_parses() {
        let text = "MemTotal:       1000 kB\nMemFree: 1 kB\nMemAvailable:    400 kB\n";
        assert_eq!(parse_meminfo(text), Some((1_024_000, 409_600)));
    }

    #[test]
    fn mac_memory_helpers() {
        let vm = "Mach Virtual Memory Statistics: (page size of 16384 bytes)\nPages free:     10.\nPages inactive:  5.\nPages speculative: 1.\n";
        assert_eq!(parse_vm_stat(vm), Some(16 * 16384));
        assert_eq!(metal_budget(48 << 30), 36 << 30);
        assert!(metal_budget(16 << 30) < 11 << 30);
    }

    #[test]
    fn private_addresses() {
        for ip in [
            "192.168.1.2",
            "10.0.0.1",
            "127.0.0.1",
            "100.100.0.1",
            "fe80::1",
            "fd00::1",
        ] {
            assert!(is_private(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["8.8.8.8", "100.200.0.1", "0.0.0.0", "2001:db8::1"] {
            assert!(!is_private(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn node_id_is_stable_hex() {
        let a = node_id("h");
        assert_eq!(a.len(), 16);
        if Path::new("/etc/machine-id").exists() {
            assert_eq!(a, node_id("h"));
        }
    }
}
