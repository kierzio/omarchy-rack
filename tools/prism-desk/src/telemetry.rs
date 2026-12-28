//! GPU telemetry (NVML via dlopen), local inference detection and Hyprland
//! fullscreen detection. Every source degrades to "unknown" when absent.

use std::collections::HashSet;
use std::ffi::{c_void, CStr};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

/// Ports of the local inference servers: llama.cpp/Qwen and Ollama.
pub const AI_PORTS: [u16; 2] = [8088, 11434];
const AI_PROCESSES: [&str; 3] = ["ollama", "llama-server", "vllm"];

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct GpuStats {
    pub temp_c: Option<u32>,
    pub util_percent: Option<u32>,
    pub power_w: Option<f32>,
}

#[repr(C)]
struct Utilization {
    gpu: u32,
    memory: u32,
}

type Device = *mut c_void;
type InitFn = unsafe extern "C" fn() -> i32;
type HandleFn = unsafe extern "C" fn(u32, *mut Device) -> i32;
type TempFn = unsafe extern "C" fn(Device, u32, *mut u32) -> i32;
type UtilFn = unsafe extern "C" fn(Device, *mut Utilization) -> i32;
type PowerFn = unsafe extern "C" fn(Device, *mut u32) -> i32;

pub struct Nvml {
    lib: *mut c_void,
    device: Device,
    temp: TempFn,
    util: UtilFn,
    power: PowerFn,
    shutdown: InitFn,
}

// SAFETY: NVML is documented as thread-safe and the handles are only read.
unsafe impl Send for Nvml {}

impl Nvml {
    pub fn load() -> Option<Self> {
        Self::load_from(c"libnvidia-ml.so.1")
    }

    fn load_from(name: &CStr) -> Option<Self> {
        // SAFETY: each symbol is transmuted to its documented NVML signature.
        unsafe {
            let lib = libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if lib.is_null() {
                return None;
            }
            macro_rules! sym {
                ($name:expr, $ty:ty) => {{
                    let p = libc::dlsym(lib, $name.as_ptr());
                    if p.is_null() {
                        libc::dlclose(lib);
                        return None;
                    }
                    std::mem::transmute::<*mut c_void, $ty>(p)
                }};
            }
            let init = sym!(c"nvmlInit_v2", InitFn);
            let shutdown = sym!(c"nvmlShutdown", InitFn);
            let handle = sym!(c"nvmlDeviceGetHandleByIndex_v2", HandleFn);
            let temp = sym!(c"nvmlDeviceGetTemperature", TempFn);
            let util = sym!(c"nvmlDeviceGetUtilizationRates", UtilFn);
            let power = sym!(c"nvmlDeviceGetPowerUsage", PowerFn);
            if init() != 0 {
                libc::dlclose(lib);
                return None;
            }
            let mut device: Device = std::ptr::null_mut();
            if handle(0, &mut device) != 0 {
                shutdown();
                libc::dlclose(lib);
                return None;
            }
            Some(Self {
                lib,
                device,
                temp,
                util,
                power,
                shutdown,
            })
        }
    }

    pub fn stats(&self) -> GpuStats {
        // SAFETY: the device handle is valid while `self` lives.
        unsafe {
            let mut t = 0;
            let mut u = Utilization { gpu: 0, memory: 0 };
            let mut mw = 0;
            GpuStats {
                temp_c: ((self.temp)(self.device, 0, &mut t) == 0).then_some(t),
                util_percent: ((self.util)(self.device, &mut u) == 0).then_some(u.gpu),
                power_w: ((self.power)(self.device, &mut mw) == 0).then(|| mw as f32 / 1000.0),
            }
        }
    }
}

impl Drop for Nvml {
    fn drop(&mut self) {
        // SAFETY: balanced with the successful init and dlopen in `load_from`.
        unsafe {
            (self.shutdown)();
            libc::dlclose(self.lib);
        }
    }
}

/// 30 °C maps to 0, 90 °C to 1.
pub fn normalize_temp(temp_c: Option<u32>) -> f32 {
    temp_c.map_or(0.25, |t| ((t as f32 - 30.0) / 60.0).clamp(0.0, 1.0))
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct AiStatus {
    /// True while a client is connected to an inference port.
    pub active: bool,
    pub connections: usize,
    /// Servers that are merely listening or running.
    pub servers: Vec<String>,
}

/// Counts established connections and listeners in `/proc/net/tcp{,6}` text.
/// Both ends of a loopback connection are listed, so the larger side is used.
pub fn parse_tcp_table(table: &str, ports: &[u16]) -> (usize, usize, Vec<u16>) {
    let (mut server_side, mut client_side) = (0, 0);
    let mut listening = Vec::new();
    for line in table.lines().skip(1) {
        let mut it = line.split_whitespace().skip(1);
        let (Some(local), Some(remote), Some(state)) = (it.next(), it.next(), it.next()) else {
            continue;
        };
        let port = |a: &str| {
            a.rsplit(':')
                .next()
                .and_then(|p| u16::from_str_radix(p, 16).ok())
        };
        let (Some(lp), Some(rp)) = (port(local), port(remote)) else {
            continue;
        };
        match state {
            "01" => {
                server_side += usize::from(ports.contains(&lp));
                client_side += usize::from(ports.contains(&rp));
            }
            "0A" if ports.contains(&lp) => listening.push(lp),
            _ => {}
        }
    }
    (server_side, client_side, listening)
}

fn detect_ai(running: &HashSet<String>) -> AiStatus {
    let (mut server, mut client, mut listening) = (0, 0, Vec::new());
    for path in ["/proc/net/tcp", "/proc/net/tcp6"] {
        if let Ok(text) = std::fs::read_to_string(path) {
            let (s, c, l) = parse_tcp_table(&text, &AI_PORTS);
            server += s;
            client += c;
            listening.extend(l);
        }
    }
    listening.sort_unstable();
    listening.dedup();
    let mut servers: Vec<String> = listening.iter().map(|p| format!(":{p}")).collect();
    servers.extend(
        AI_PROCESSES
            .iter()
            .filter(|n| running.contains(**n))
            .map(|n| n.to_string()),
    );
    let connections = server.max(client);
    AiStatus {
        active: connections > 0,
        connections,
        servers,
    }
}

fn processes() -> impl Iterator<Item = (u32, std::path::PathBuf)> {
    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| Some((e.file_name().to_str()?.parse().ok()?, e.path())))
}

fn process_names() -> HashSet<String> {
    processes()
        .filter_map(|(_, p)| std::fs::read_to_string(p.join("comm")).ok())
        .map(|c| c.trim_end().to_string())
        .collect()
}

pub fn process_running(name: &str) -> bool {
    process_names().contains(name)
}

/// Other `prism-desk run` processes.
pub fn renderer_pids() -> Vec<u32> {
    processes()
        .filter(|(pid, _)| *pid != std::process::id())
        .filter(|(_, p)| {
            let Ok(cmd) = std::fs::read(p.join("cmdline")) else {
                return false;
            };
            let mut args = cmd.split(|b| *b == 0);
            let exe = args.next().unwrap_or_default();
            exe.rsplit(|b| *b == b'/').next() == Some(b"prism-desk") && args.next() == Some(b"run")
        })
        .map(|(pid, _)| pid)
        .collect()
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Fullscreen {
    pub hyprland: bool,
    /// The focused window is truly fullscreen (typically a game).
    pub focused: bool,
    /// Monitors whose visible workspace is covered.
    pub monitors: Vec<String>,
}

impl Fullscreen {
    pub fn covers(&self, monitor: &str) -> bool {
        self.focused || self.monitors.iter().any(|m| m == monitor)
    }
}

/// Hyprland reports `fullscreen` as 0/1/2 (none/maximized/fullscreen); older
/// releases used a bool.
pub fn window_is_fullscreen(window: &Value) -> bool {
    match window.get("fullscreen") {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_u64().is_some_and(|v| v >= 2),
        _ => false,
    }
}

pub fn covered_monitors(monitors: &Value, workspaces: &Value) -> Vec<String> {
    let empty = Vec::new();
    let workspaces = workspaces.as_array().unwrap_or(&empty);
    monitors
        .as_array()
        .unwrap_or(&empty)
        .iter()
        .filter(|m| {
            let active = &m["activeWorkspace"]["id"];
            workspaces
                .iter()
                .any(|w| &w["id"] == active && w["hasfullscreen"].as_bool() == Some(true))
        })
        .filter_map(|m| m["name"].as_str().map(str::to_string))
        .collect()
}

fn hyprctl(what: &str) -> Option<Value> {
    let out = Command::new("hyprctl").args([what, "-j"]).output().ok()?;
    out.status
        .success()
        .then(|| serde_json::from_slice(&out.stdout).ok())
        .flatten()
}

fn detect_fullscreen() -> Fullscreen {
    let Some(window) = hyprctl("activewindow") else {
        return Fullscreen::default();
    };
    let monitors = match (hyprctl("monitors"), hyprctl("workspaces")) {
        (Some(m), Some(w)) => covered_monitors(&m, &w),
        _ => Vec::new(),
    };
    Fullscreen {
        hyprland: true,
        focused: window_is_fullscreen(&window),
        monitors,
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Monitor {
    pub name: String,
    pub width: u64,
    pub height: u64,
    pub refresh: f64,
}

pub fn monitors() -> Vec<Monitor> {
    let Some(Value::Array(list)) = hyprctl("monitors") else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|m| {
            Some(Monitor {
                name: m["name"].as_str()?.to_string(),
                width: m["width"].as_u64()?,
                height: m["height"].as_u64()?,
                refresh: m["refreshRate"].as_f64()?,
            })
        })
        .collect()
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Snapshot {
    pub gpu: Option<GpuStats>,
    pub ai: AiStatus,
    pub fullscreen: Fullscreen,
    pub locked: bool,
}

pub struct Sampler {
    nvml: Option<Nvml>,
}

impl Sampler {
    pub fn new() -> Self {
        Self { nvml: Nvml::load() }
    }

    pub fn sample(&self) -> Snapshot {
        let running = process_names();
        Snapshot {
            gpu: self.nvml.as_ref().map(Nvml::stats),
            ai: detect_ai(&running),
            fullscreen: detect_fullscreen(),
            locked: running.contains("hyprlock"),
        }
    }
}

/// Samples on a background thread so slow sources never stall a frame.
pub struct Monitorer {
    latest: Arc<Mutex<Snapshot>>,
    stop: Arc<AtomicBool>,
}

impl Monitorer {
    pub fn spawn(interval: Duration) -> Self {
        let sampler = Sampler::new();
        let latest = Arc::new(Mutex::new(sampler.sample()));
        let stop = Arc::new(AtomicBool::new(false));
        let (out, flag) = (latest.clone(), stop.clone());
        std::thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                std::thread::sleep(interval);
                let snap = sampler.sample();
                *out.lock().unwrap_or_else(|e| e.into_inner()) = snap;
            }
        });
        Self { latest, stop }
    }

    pub fn latest(&self) -> Snapshot {
        self.latest
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl Drop for Monitorer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn nvml_is_graceful() {
        assert!(Nvml::load_from(c"libprism-desk-no-such-library.so").is_none());
        // A real library that lacks the NVML symbols.
        assert!(Nvml::load_from(c"libc.so.6").is_none());
        // With or without an NVIDIA GPU this must neither crash nor invent data.
        if let Some(n) = Nvml::load() {
            let s = n.stats();
            assert!(s.temp_c.is_none_or(|t| t < 150));
            assert!(s.util_percent.is_none_or(|u| u <= 100));
        }
    }

    #[test]
    fn tcp_table_counts_connections_once() {
        let t = "header\n\
          0: 0100007F:1F98 00000000:0000 0A x\n\
          1: 0100007F:1F98 0100007F:D000 01 x\n\
          2: 0100007F:D000 0100007F:1F98 01 x\n\
          3: 0100007F:0050 0100007F:D001 01 x\n";
        assert_eq!(parse_tcp_table(t, &AI_PORTS), (1, 1, vec![8088]));
    }

    #[test]
    fn fullscreen_parsing() {
        assert!(window_is_fullscreen(&json!({"fullscreen": 2})));
        assert!(window_is_fullscreen(&json!({"fullscreen": true})));
        assert!(!window_is_fullscreen(&json!({"fullscreen": 1})));
        assert!(!window_is_fullscreen(&json!({})));
        let m = json!([
            {"name": "DP-2", "activeWorkspace": {"id": 2}},
            {"name": "DP-3", "activeWorkspace": {"id": 11}},
        ]);
        let w = json!([{"id": 2, "hasfullscreen": false}, {"id": 11, "hasfullscreen": true}]);
        assert_eq!(covered_monitors(&m, &w), vec!["DP-3"]);
    }
}
