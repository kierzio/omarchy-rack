//! Command-line interface and command implementations.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde_json::json;

use crate::config::Config;
use crate::discovery::{self, Peer};
use crate::planner::{MIB, ModelPlan, PlanOptions};
use crate::supervisor::{self, LlamaSupport, RpcNode};
use crate::{gguf, mac, worker};

#[derive(Debug, Parser)]
#[command(
    name = "hivemind",
    version,
    about = "Zero-config heterogeneous LAN AI cluster orchestrator for llama.cpp"
)]
pub struct Cli {
    /// Print machine-readable JSON.
    #[arg(long, global = true)]
    pub json: bool,
    /// Config file [default: ~/.config/hivemind/config.toml].
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Show this machine, the local llama.cpp, the proxy and visible peers.
    Status {
        #[arg(long, default_value_t = 1500)]
        timeout_ms: u64,
    },
    /// Discover hivemind workers on the LAN.
    Scan {
        #[arg(long, default_value_t = 1500)]
        timeout_ms: u64,
    },
    /// Compute llama.cpp offload flags for a model.
    Plan {
        #[arg(long)]
        model: PathBuf,
        /// Context size [default: 32768].
        #[arg(long)]
        ctx: Option<u32>,
        /// Use these peers instead of discovery: host:port[=16G], comma separated.
        #[arg(long, value_delimiter = ',')]
        rpc_nodes: Vec<RpcNode>,
    },
    /// Run rpc-server and advertise this machine to the cluster.
    Worker {
        /// RPC port [default: 50052].
        #[arg(long)]
        port: Option<u16>,
    },
    /// Run the OpenAI-compatible proxy, optionally managing llama-server.
    Serve {
        /// Listen port on 127.0.0.1 [default: 8090].
        #[arg(long)]
        port: Option<u16>,
        /// Plan and supervise llama-server for this model.
        #[arg(long)]
        model: Option<PathBuf>,
        /// Context size [default: 32768].
        #[arg(long)]
        ctx: Option<u32>,
    },
    /// Print a bootstrap script for a macOS worker.
    InitMac,
}

fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
}

/// Peer-supplied text must not carry terminal escape sequences.
fn clean(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(64).collect()
}

fn quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:,=+".contains(c))
    {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

fn print_peers(peers: &[Peer]) {
    if peers.is_empty() {
        println!("No peers found. Run `hivemind worker` on another machine on this LAN.");
        return;
    }
    for p in peers {
        let rpc = p.rpc_endpoint().unwrap_or_else(|| "no rpc-server".into());
        println!(
            "  {:<20} {:<15} {:<6} {:<6} accel {:>10}  ram {:>10}  {}",
            clean(&p.beacon.hostname),
            p.address,
            p.beacon.backend.as_str(),
            clean(&p.beacon.os),
            gib(p.beacon.vram_bytes),
            gib(p.beacon.ram_bytes),
            rpc
        );
    }
}

fn print_plan(plan: &ModelPlan, support: &LlamaSupport) {
    let m = &plan.model;
    println!("Model      {}", m.name.as_deref().unwrap_or("unknown"));
    println!(
        "Arch       {}{}",
        m.arch.as_deref().unwrap_or("unknown"),
        if m.has_ple {
            " (PLE n-gram engram)"
        } else {
            ""
        }
    );
    println!(
        "Files      {} shard(s), {}",
        m.shards.len(),
        gib(m.total_bytes)
    );
    if m.parsed {
        println!(
            "Weights    dense {}, routed experts {}, engram {}, {} layers",
            gib(m.dense_bytes()),
            gib(m.expert_bytes()),
            gib(m.ple_bytes),
            m.layers.len()
        );
    }
    println!("\nDevices (estimated use / usable):");
    if plan.allocations.is_empty() {
        println!("  none (CPU only)");
    }
    for a in &plan.allocations {
        println!(
            "  {:<32} {:<6} {:>3} layers  {} / {}",
            clean(&a.device.name),
            a.device.backend,
            a.layers,
            gib(a.estimated_bytes),
            gib(a.device.usable_bytes)
        );
    }
    for w in &plan.warnings {
        println!("warning: {}", clean_long(w));
    }
    let server = support
        .server
        .as_ref()
        .map_or("llama-server".into(), |p| p.display().to_string());
    let args: Vec<String> = supervisor::server_args(plan, support)
        .iter()
        .map(|a| quote(a))
        .collect();
    println!("\n{} {}", quote(&server), args.join(" "));
}

fn clean_long(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

async fn proxy_status(port: u16) -> Option<serde_json::Value> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(800))
        .build()
        .ok()?;
    let response = client
        .get(format!("http://127.0.0.1:{port}/hivemind/status"))
        .send()
        .await
        .ok()?;
    response.error_for_status().ok()?.json().await.ok()
}

async fn scan(config: &Config, timeout_ms: u64) -> Result<Vec<Peer>> {
    let id = worker::detect().node_id;
    discovery::scan(config, &id, Duration::from_millis(timeout_ms)).await
}

pub async fn run(cli: Cli) -> Result<()> {
    let config = Config::load(cli.config.as_deref())?;
    let out_json = |v: &serde_json::Value| -> Result<()> {
        println!("{}", serde_json::to_string_pretty(v)?);
        Ok(())
    };
    match cli.command {
        Command::Status { timeout_ms } => {
            let local = worker::detect();
            let support = supervisor::probe_llama(&config).await;
            let proxy = proxy_status(config.proxy_port).await;
            let peers = scan(&config, timeout_ms).await;
            let (peers, scan_error) = match peers {
                Ok(p) => (p, None),
                Err(e) => (Vec::new(), Some(format!("{e:#}"))),
            };
            let rpc_server = crate::config::find_binary("rpc-server", config.rpc_server.as_deref())
                .or_else(|| {
                    crate::config::find_binary("ggml-rpc-server", config.rpc_server.as_deref())
                });
            if cli.json {
                return out_json(&json!({
                    "local": local, "llama": support, "rpc_server": rpc_server,
                    "proxy": proxy, "peers": peers, "scan_error": scan_error,
                }));
            }
            println!(
                "Node     {} ({}, {} {})",
                local.hostname, local.node_id, local.os, local.arch
            );
            println!("Backend  {}", local.backend.as_str());
            for g in &local.gpus {
                println!(
                    "GPU      {}: {} free of {}",
                    g.name,
                    gib(g.free_bytes),
                    gib(g.total_bytes)
                );
            }
            println!(
                "RAM      {} available of {}",
                gib(local.ram_available_bytes),
                gib(local.ram_bytes)
            );
            let path = |p: &Option<PathBuf>| {
                p.as_ref()
                    .map_or("not found".into(), |p| p.display().to_string())
            };
            let rpc = match support.rpc {
                Some(true) => "RPC enabled",
                Some(false) => "no RPC support: rebuild llama.cpp with -DGGML_RPC=ON to use peers",
                None => "RPC support unknown",
            };
            println!("llama    {} ({rpc})", path(&support.server));
            println!("rpc      {}", path(&rpc_server));
            match &proxy {
                Some(p) => println!(
                    "Proxy    running on 127.0.0.1:{} (backend {})",
                    config.proxy_port,
                    p["backend"].as_str().unwrap_or("unknown")
                ),
                None => println!("Proxy    not running (start with `hivemind serve`)"),
            }
            println!("\nPeers:");
            if let Some(e) = scan_error {
                println!("  scan failed: {e}");
            } else {
                print_peers(&peers);
            }
        }
        Command::Scan { timeout_ms } => {
            let peers = scan(&config, timeout_ms).await?;
            if cli.json {
                return out_json(&json!({ "peers": peers }));
            }
            print_peers(&peers);
        }
        Command::Plan {
            model,
            ctx,
            rpc_nodes,
        } => {
            let info = gguf::inspect(&model)?;
            let local = worker::detect();
            let support = supervisor::probe_llama(&config).await;
            // Manual nodes still benefit from beacons for capacity, but a failed scan is not fatal then.
            let peers =
                match discovery::scan(&config, &local.node_id, Duration::from_millis(1500)).await {
                    Ok(p) => p,
                    Err(e) => {
                        eprintln!("warning: discovery failed: {e:#}");
                        Vec::new()
                    }
                };
            let options = PlanOptions::from_config(&config, ctx.unwrap_or(config.ctx));
            let plan = supervisor::build_plan(
                info, &local, &peers, &rpc_nodes, options, &support, &config,
            );
            if cli.json {
                return out_json(&json!({
                    "plan": plan,
                    "server_args": supervisor::server_args(&plan, &support),
                    "vram_reserve_bytes": config.vram_reserve_mb.saturating_mul(MIB),
                }));
            }
            print_plan(&plan, &support);
        }
        Command::Worker { port } => {
            let port = port.unwrap_or(config.rpc_port);
            if cli.json {
                let capacity = worker::detect();
                out_json(&json!({ "worker": capacity.beacon(port) }))?;
            }
            worker::run(config, port).await?;
        }
        Command::Serve { port, model, ctx } => {
            let port = port.unwrap_or(config.proxy_port);
            let model = model.or_else(|| config.model.clone());
            let ctx = ctx.unwrap_or(config.ctx);
            if cli.json {
                out_json(
                    &json!({ "listen": format!("127.0.0.1:{port}"), "model": model, "ctx": ctx }),
                )?;
            }
            supervisor::serve(config, port, model, ctx).await?;
        }
        Command::InitMac => {
            let server = crate::config::find_binary("llama-server", config.llama_server.as_deref());
            let commit = match server {
                Some(server) => {
                    let out = tokio::process::Command::new(&server)
                        .arg("--version")
                        .kill_on_drop(true)
                        .output();
                    let out = tokio::time::timeout(Duration::from_secs(10), out)
                        .await
                        .context("llama-server --version timed out")??;
                    let text = [out.stdout, out.stderr].concat();
                    mac::parse_commit(&String::from_utf8_lossy(&text))
                }
                None => None,
            };
            let script = mac::script(&config, commit.as_deref());
            if cli.json {
                return out_json(&json!({ "llama_commit": commit, "script": script }));
            }
            print!("{script}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_is_well_formed() {
        Cli::command().debug_assert();
        let cli = Cli::try_parse_from([
            "hivemind",
            "plan",
            "--model",
            "m",
            "--rpc-nodes",
            "a:1,b:2=8G",
            "--json",
        ])
        .unwrap();
        assert!(cli.json);
        let Command::Plan { rpc_nodes, .. } = cli.command else {
            panic!("wrong command")
        };
        assert_eq!(rpc_nodes.len(), 2);
    }

    #[test]
    fn shell_quoting() {
        assert_eq!(quote("-ngl"), "-ngl");
        assert_eq!(quote(r"a=CPU,\.x"), r"'a=CPU,\.x'");
    }
}
