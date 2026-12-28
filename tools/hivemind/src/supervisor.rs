//! Turns discovered peers into a plan, and runs `serve` with failover.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};

use crate::config::{Config, find_binary};
use crate::discovery::{self, Backend, Peer, SharedPeers};
use crate::gguf::ModelInfo;
use crate::planner::{ComputeDevice, DeviceKind, MIB, ModelPlan, PlanOptions, plan};
use crate::proxy::{AppState, ClusterState, router};
use crate::worker::{self, Capacity};

/// What the installed `llama-server` can do, read from its own output.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct LlamaSupport {
    pub server: Option<PathBuf>,
    /// `None` when it could not be determined.
    pub rpc: Option<bool>,
    pub load_mode: bool,
    pub fit: bool,
}

async fn run_quiet(bin: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(10), out)
        .await
        .ok()?
        .ok()?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    Some(text)
}

pub async fn probe_llama(config: &Config) -> LlamaSupport {
    let Some(server) = find_binary("llama-server", config.llama_server.as_deref()) else {
        return LlamaSupport::default();
    };
    let help = run_quiet(&server, &["--help"]).await.unwrap_or_default();
    // Port 9 (discard) is never a real RPC server; only the error text matters.
    let rpc = if !help.contains("--rpc") {
        (!help.is_empty()).then_some(false)
    } else {
        run_quiet(&server, &["--rpc", "127.0.0.1:9", "--list-devices"])
            .await
            .map(|out| !out.contains("RPC not supported"))
    };
    LlamaSupport {
        server: Some(server),
        rpc,
        load_mode: help.contains("--load-mode"),
        fit: help.contains("--fit "),
    }
}

/// Command-line arguments for this particular `llama-server`.
pub fn server_args(plan: &ModelPlan, support: &LlamaSupport) -> Vec<String> {
    let mut args = plan.llama_args();
    // Older builds mmap by default and have no --load-mode flag.
    if plan.mmap && support.load_mode {
        args.extend(["--load-mode".into(), "mmap".into()]);
    }
    // The plan is explicit; llama.cpp's auto-fit must not second-guess it.
    if support.fit {
        args.extend(["--fit".into(), "off".into()]);
    }
    args
}

/// A manual peer, `host:port` or `host:port=16G`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcNode {
    pub endpoint: String,
    pub bytes: Option<u64>,
}

impl std::str::FromStr for RpcNode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let (endpoint, size) = match s.split_once('=') {
            Some((e, v)) => (e, Some(v)),
            None => (s, None),
        };
        let valid = endpoint.rsplit_once(':').is_some_and(|(host, port)| {
            !host.is_empty()
                && host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || ".-_".contains(c))
                && port.parse::<u16>().is_ok_and(|p| p > 0)
        });
        if !valid {
            return Err(format!("`{endpoint}` is not host:port"));
        }
        let bytes = size
            .map(|v| {
                let (number, unit) = match v.to_ascii_uppercase() {
                    u if u.ends_with('G') => (u[..u.len() - 1].to_string(), 1u64 << 30),
                    u if u.ends_with('M') => (u[..u.len() - 1].to_string(), MIB),
                    u => (u, MIB),
                };
                number
                    .parse::<u64>()
                    .ok()
                    .and_then(|n| n.checked_mul(unit))
                    .ok_or_else(|| format!("`{v}` is not a size like 16G or 12000M"))
            })
            .transpose()?;
        Ok(Self {
            endpoint: endpoint.into(),
            bytes,
        })
    }
}

fn peer_device(peer: &Peer, endpoint: String, config: &Config) -> ComputeDevice {
    let free = if peer.beacon.backend == Backend::Cpu {
        peer.beacon.ram_bytes / 2
    } else {
        peer.beacon.vram_bytes
    };
    ComputeDevice {
        kind: DeviceKind::Rpc {
            endpoint,
            node_id: peer.beacon.node_id.clone(),
        },
        name: peer.beacon.hostname.clone(),
        backend: peer.beacon.backend.as_str().into(),
        usable_bytes: free.saturating_sub(config.vram_reserve_mb.saturating_mul(MIB)),
    }
}

/// Builds the device list from local GPUs plus either discovered or manual peers.
pub fn devices(
    local: &Capacity,
    peers: &[Peer],
    manual: &[RpcNode],
    config: &Config,
) -> (Vec<ComputeDevice>, Vec<String>) {
    let reserve = config.vram_reserve_mb.saturating_mul(MIB);
    let mut warnings = Vec::new();
    let mut out: Vec<ComputeDevice> = local
        .gpus
        .iter()
        .map(|g| ComputeDevice {
            kind: DeviceKind::Local,
            name: g.name.clone(),
            backend: local.backend.as_str().into(),
            usable_bytes: g.free_bytes.saturating_sub(reserve),
        })
        .collect();

    if !manual.is_empty() {
        for node in manual {
            let known = peers
                .iter()
                .find(|p| p.rpc_endpoint().as_deref() == Some(node.endpoint.as_str()));
            let mut device = match known {
                Some(p) => peer_device(p, node.endpoint.clone(), config),
                None => {
                    if node.bytes.is_none() {
                        warnings.push(format!(
                            "{}: no beacon seen, assuming {} MiB (override with {}=16G)",
                            node.endpoint, config.default_peer_vram_mb, node.endpoint
                        ));
                    }
                    ComputeDevice {
                        kind: DeviceKind::Rpc {
                            endpoint: node.endpoint.clone(),
                            node_id: node.endpoint.clone(),
                        },
                        name: node.endpoint.clone(),
                        backend: "unknown".into(),
                        usable_bytes: config
                            .default_peer_vram_mb
                            .saturating_mul(MIB)
                            .saturating_sub(reserve),
                    }
                }
            };
            if let Some(bytes) = node.bytes {
                device.usable_bytes = bytes.saturating_sub(reserve);
            }
            out.push(device);
        }
        return (out, warnings);
    }

    for peer in peers {
        let name = &peer.beacon.hostname;
        let Some(endpoint) = peer.rpc_endpoint() else {
            warnings.push(format!("{name}: skipped, no rpc-server running there"));
            continue;
        };
        if !config.allowed_peers.is_empty() && !config.allowed_peers.contains(&peer.address) {
            warnings.push(format!(
                "{name}: skipped, {} is not in allowed_peers",
                peer.address
            ));
        } else if !worker::is_private(peer.address) {
            warnings.push(format!(
                "{name}: skipped, {} is not a private address",
                peer.address
            ));
        } else if peer.beacon.backend == Backend::Cpu && !config.use_cpu_peers {
            warnings.push(format!(
                "{name}: skipped CPU-only peer (use_cpu_peers = false)"
            ));
        } else {
            out.push(peer_device(peer, endpoint, config));
        }
    }
    (out, warnings)
}

/// Plans a model for this machine and its peers.
pub fn build_plan(
    model: ModelInfo,
    local: &Capacity,
    peers: &[Peer],
    manual: &[RpcNode],
    options: PlanOptions,
    support: &LlamaSupport,
    config: &Config,
) -> ModelPlan {
    let (mut devices, mut warnings) = devices(local, peers, manual, config);
    if support.rpc == Some(false) && devices.iter().any(|d| d.kind != DeviceKind::Local) {
        devices.retain(|d| d.kind == DeviceKind::Local);
        warnings.push("remote peers ignored: llama-server has no RPC support (rebuild llama.cpp with -DGGML_RPC=ON)".into());
    } else if support.rpc == Some(false) {
        warnings.push("llama-server has no RPC support; rebuild llama.cpp with -DGGML_RPC=ON before adding peers".into());
    }
    if support.server.is_none() {
        warnings.push("llama-server not found in PATH or ~/.local/bin".into());
    }
    let mut result = plan(model, devices, options);
    warnings.append(&mut result.warnings);
    let busy: u64 = local
        .gpus
        .iter()
        .map(|g| g.total_bytes.saturating_sub(g.free_bytes))
        .sum();
    if (!result.fits || result.expert_layers_on_cpu > 0) && busy > 1024 * MIB {
        warnings.push(format!(
            "{} MiB of local VRAM is in use by other processes; free it and re-plan to offload more",
            busy / MIB
        ));
    }
    result.warnings = warnings;
    result
}

/// Peers whose RPC port accepts a TCP connection right now.
async fn reachable(peers: Vec<Peer>) -> Vec<Peer> {
    let mut out = Vec::new();
    for peer in peers {
        let Some(endpoint) = peer.rpc_endpoint() else {
            out.push(peer);
            continue;
        };
        let connect = TcpStream::connect(endpoint);
        if matches!(
            tokio::time::timeout(Duration::from_secs(1), connect).await,
            Ok(Ok(_))
        ) {
            out.push(peer);
        } else {
            eprintln!(
                "{}: advertised but unreachable, leaving it out",
                peer.beacon.hostname
            );
        }
    }
    out
}

fn rpc_ids(peers: &[Peer]) -> BTreeSet<String> {
    peers
        .iter()
        .filter(|p| p.rpc_endpoint().is_some())
        .map(|p| p.beacon.node_id.clone())
        .collect()
}

struct Managed {
    child: Child,
    plan: ModelPlan,
    url: String,
    ready: bool,
    /// Every peer offering RPC when this backend started, used or not.
    known: BTreeSet<String>,
}

async fn free_port() -> Result<u16> {
    Ok(TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await?
        .local_addr()?
        .port())
}

async fn start_backend(
    plan: ModelPlan,
    support: &LlamaSupport,
    config: &Config,
) -> Result<Managed> {
    let server = support.server.as_ref().context("llama-server not found")?;
    let port = free_port().await?;
    let mut args = server_args(&plan, support);
    args.extend(config.extra_server_args.iter().cloned());
    args.extend([
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        port.to_string(),
    ]);
    eprintln!("starting {} {}", server.display(), args.join(" "));
    let mut cmd = Command::new(server);
    cmd.args(&args)
        // Match NVML's GPU numbering so --tensor-split lines up.
        .env("CUDA_DEVICE_ORDER", "PCI_BUS_ID")
        .stdin(Stdio::null());
    worker::die_with_parent(&mut cmd);
    Ok(Managed {
        child: cmd.spawn().context("starting llama-server")?,
        plan,
        url: format!("http://127.0.0.1:{port}"),
        ready: false,
        known: BTreeSet::new(),
    })
}

struct Supervisor {
    config: Config,
    model: ModelInfo,
    ctx: u32,
    support: LlamaSupport,
    peers: SharedPeers,
    state: AppState,
}

impl Supervisor {
    async fn current_plan(&self) -> Result<ModelPlan> {
        let found = discovery::lock(&self.peers).snapshot();
        let found = reachable(found).await;
        // Read free VRAM only after any previous backend has exited.
        let local = tokio::task::spawn_blocking(worker::detect).await?;
        let plan = build_plan(
            self.model.clone(),
            &local,
            &found,
            &[],
            PlanOptions::from_config(&self.config, self.ctx),
            &self.support,
            &self.config,
        );
        for w in &plan.warnings {
            eprintln!("warning: {w}");
        }
        self.state.update(|s| s.local = local);
        Ok(plan)
    }

    async fn run(self) -> Result<()> {
        let health = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()?;
        let mut managed: Option<Managed> = None;
        let mut pending: Option<ModelPlan> = None;
        let mut failures = 0u32;
        let mut retry_at = Instant::now();
        // Give beacons a moment to arrive before the first plan.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tick.tick().await;
            let (lost, snapshot) = {
                let mut table = discovery::lock(&self.peers);
                (table.expire(Instant::now()), table.snapshot())
            };
            self.state.update(|s| s.peers = snapshot.clone());

            if let Some(m) = &mut managed {
                let used = m.plan.peer_ids();
                let dropped: Vec<&str> = lost
                    .iter()
                    .map(|p| p.beacon.node_id.as_str())
                    .filter(|id| used.contains(*id))
                    .collect();
                // A goodbye removes a peer without it ever expiring.
                let present: BTreeSet<&str> =
                    snapshot.iter().map(|p| p.beacon.node_id.as_str()).collect();
                let missing: Vec<String> = used
                    .iter()
                    .filter(|id| !present.contains(id.as_str()))
                    .cloned()
                    .collect();
                let joined = self.config.replan_on_join && !rpc_ids(&snapshot).is_subset(&m.known);
                if !missing.is_empty() || !dropped.is_empty() {
                    eprintln!("peer(s) {} dropped; rebalancing", missing.join(", "));
                    let next = missing
                        .iter()
                        .fold(m.plan.clone(), |p, id| p.rebalance_on_node_drop(id));
                    self.stop(&mut managed).await;
                    pending = Some(next);
                } else if joined {
                    eprintln!("new peer joined; replanning");
                    self.stop(&mut managed).await;
                } else if let Some(status) = m.child.try_wait()? {
                    failures += 1;
                    let delay = Duration::from_secs(1 << failures.min(6));
                    eprintln!(
                        "llama-server exited ({status}); retrying in {}s",
                        delay.as_secs()
                    );
                    retry_at = Instant::now() + delay;
                    self.stop(&mut managed).await;
                    self.state.update(|s| s.backend = "failed".into());
                } else if !m.ready {
                    let ok = health.get(format!("{}/health", m.url)).send().await;
                    if ok.is_ok_and(|r| r.status().is_success()) {
                        m.ready = true;
                        failures = 0;
                        eprintln!("backend ready at {}", m.url);
                        let url = m.url.clone();
                        self.state.update(|s| {
                            s.backend = "ready".into();
                            s.upstream = Some(url);
                        });
                    }
                }
            }

            if managed.is_none() && Instant::now() >= retry_at {
                self.state.update(|s| s.backend = "planning".into());
                let next = match pending.take() {
                    Some(p) => p,
                    None => self.current_plan().await?,
                };
                self.state.update(|s| s.plan = Some(next.clone()));
                match start_backend(next, &self.support, &self.config).await {
                    Ok(mut m) => {
                        m.known = rpc_ids(&discovery::lock(&self.peers).snapshot());
                        managed = Some(m);
                        self.state.update(|s| s.backend = "starting".into());
                    }
                    Err(e) => {
                        eprintln!("{e:#}");
                        failures += 1;
                        retry_at = Instant::now() + Duration::from_secs(1 << failures.min(6));
                        self.state.update(|s| s.backend = "failed".into());
                    }
                }
            }
        }
    }

    async fn stop(&self, managed: &mut Option<Managed>) {
        self.state.update(|s| s.upstream = None);
        if let Some(mut m) = managed.take() {
            let _ = m.child.kill().await;
        }
    }
}

/// Runs the proxy, and supervises a backend when a model is given.
pub async fn serve(config: Config, port: u16, model: Option<PathBuf>, ctx: u32) -> Result<()> {
    let model = model.map(|p| crate::gguf::inspect(&p)).transpose()?;
    let local = worker::detect();
    let support = probe_llama(&config).await;
    if model.is_some() && support.server.is_none() {
        bail!("llama-server not found; set llama_server in the config");
    }
    let state = AppState::new(ClusterState {
        local: local.clone(),
        peers: Vec::new(),
        plan: None,
        backend: if model.is_some() {
            "planning"
        } else {
            "external"
        }
        .into(),
        upstream: model.is_none().then(|| config.upstream_url.clone()),
    })?;
    let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let listener = TcpListener::bind(address)
        .await
        .with_context(|| format!("binding {address}"))?;
    eprintln!("hivemind proxy on http://{address} (OpenAI base URL http://{address}/v1)");

    let peers = discovery::shared_table(&config, &local.node_id);
    let discovery_task = {
        let (config, peers) = (config.clone(), peers.clone());
        async move {
            if let Err(e) = discovery::run_listener(config, peers).await {
                eprintln!("warning: discovery disabled: {e:#}");
            }
            std::future::pending::<()>().await
        }
    };
    let manage = {
        let (state, peers, config) = (state.clone(), peers.clone(), config.clone());
        async move {
            match model {
                Some(model) => {
                    Supervisor {
                        config,
                        model,
                        ctx,
                        support,
                        peers,
                        state,
                    }
                    .run()
                    .await
                }
                None => {
                    let mut tick = tokio::time::interval(Duration::from_secs(1));
                    loop {
                        tick.tick().await;
                        let snapshot = {
                            let mut table = discovery::lock(&peers);
                            table.expire(Instant::now());
                            table.snapshot()
                        };
                        state.update(|s| s.peers = snapshot);
                    }
                }
            }
        }
    };

    // Dropping the other futures on exit kills any managed llama-server.
    tokio::select! {
        r = axum::serve(listener, router(state)) => r.context("proxy server failed"),
        r = manage => r,
        _ = discovery_task => Ok(()),
        _ = worker::shutdown_signal() => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::{API_VERSION, Beacon, Source};
    use crate::worker::Gpu;

    fn local() -> Capacity {
        Capacity {
            node_id: "me".into(),
            hostname: "head".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
            backend: Backend::Cuda,
            gpus: vec![Gpu {
                name: "g".into(),
                total_bytes: 8 << 30,
                free_bytes: 6 << 30,
            }],
            ram_bytes: 32 << 30,
            ram_available_bytes: 16 << 30,
        }
    }

    fn peer(ip: &str, backend: Backend, rpc_port: u16) -> Peer {
        Peer {
            beacon: Beacon {
                node_id: ip.into(),
                hostname: ip.into(),
                os: "macos".into(),
                arch: "aarch64".into(),
                backend,
                vram_bytes: 16 << 30,
                ram_bytes: 24 << 30,
                rpc_port,
                api_version: API_VERSION,
                timestamp: 0,
            },
            address: ip.parse().unwrap(),
            source: Source::Udp,
            last_seen: Instant::now(),
        }
    }

    #[test]
    fn rpc_node_syntax() {
        let n: RpcNode = "mac.local:50052=16G".parse().unwrap();
        assert_eq!(n.bytes, Some(16 << 30));
        assert!("10.0.0.2:50052".parse::<RpcNode>().is_ok());
        for bad in ["nohost", "h:0", "h:1=big", "a b:1", "h:1,evil:2"] {
            assert!(bad.parse::<RpcNode>().is_err(), "{bad}");
        }
    }

    #[test]
    fn only_eligible_peers_become_devices() {
        let peers = [
            peer("192.168.1.2", Backend::Metal, 50052),
            peer("192.168.1.3", Backend::Metal, 0),
            peer("8.8.8.8", Backend::Cuda, 50052),
            peer("192.168.1.4", Backend::Cpu, 50052),
        ];
        let (d, warnings) = devices(&local(), &peers, &[], &Config::default());
        assert_eq!(d.len(), 2);
        assert_eq!(warnings.len(), 3);
        let config = Config {
            allowed_peers: vec!["10.0.0.1".parse().unwrap()],
            ..Config::default()
        };
        assert_eq!(devices(&local(), &peers, &[], &config).0.len(), 1);
    }

    #[test]
    fn peers_are_dropped_when_llama_lacks_rpc() {
        let support = LlamaSupport {
            server: Some("x".into()),
            rpc: Some(false),
            ..Default::default()
        };
        let config = Config::default();
        let p = build_plan(
            ModelInfo::default(),
            &local(),
            &[peer("192.168.1.2", Backend::Metal, 50052)],
            &[],
            PlanOptions::from_config(&config, 4096),
            &support,
            &config,
        );
        assert!(p.rpc.is_empty());
        assert!(p.warnings.iter().any(|w| w.contains("GGML_RPC")));
    }
}
