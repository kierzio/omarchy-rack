//! Command-line interface and the lifecycle of a running display.

use std::fs;
use std::io::{IsTerminal, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Parser, Subcommand};
use serde::{Deserialize, Serialize};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;

use crate::encoder::{self, CaptureConfig};
use crate::hyprland::{self, Hyprland};
use crate::input::{self, Injector, InputCommand, Target};
use crate::presets::{self, DisplaySpec, Orientation, Overrides, Position};
use crate::qr;
use crate::server::{self, ServerConfig};

#[derive(Debug, Parser)]
#[command(
    name = "ghost-display",
    version,
    about = "Use any browser as an extra Hyprland monitor"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create a virtual display and serve it until Ctrl+C
    Start(StartArgs),
    /// List the device presets
    Presets,
    /// Show encoders, GPUs, helper programs and monitors
    Probe,
    /// Stop all running virtual displays
    Stop,
    /// Show running virtual displays
    Status,
}

#[derive(Debug, Args)]
pub struct StartArgs {
    /// Device preset (see `ghost-display presets`)
    #[arg(long, default_value = "macbook-14")]
    pub preset: String,
    /// Logical width
    #[arg(long)]
    pub width: Option<u32>,
    /// Logical height
    #[arg(long)]
    pub height: Option<u32>,
    /// Hyprland scale factor
    #[arg(long)]
    pub scale: Option<f64>,
    /// Refresh rate and maximum stream frame rate
    #[arg(long)]
    pub fps: Option<u32>,
    /// Rotate the preset
    #[arg(long, value_enum)]
    pub orientation: Option<Orientation>,
    /// Side of the existing monitors to attach to
    #[arg(long, value_enum, default_value = "right")]
    pub pos: Position,
    /// Address to listen on
    #[arg(long, default_value_t = IpAddr::V4(Ipv4Addr::UNSPECIFIED))]
    pub bind: IpAddr,
    #[arg(long, default_value_t = 5920)]
    pub port: u16,
    /// Disable the access token (anyone on the network can watch and type!)
    #[arg(long)]
    pub no_auth: bool,
    /// Offer only the JPEG stream
    #[arg(long)]
    pub no_h264: bool,
    /// JPEG quality, 1-100
    #[arg(long, default_value_t = 80, value_parser = clap::value_parser!(u8).range(1..=100))]
    pub quality: u8,
    /// Streamed resolution as a fraction of native (0.1-1.0). Below 1.0 grim
    /// resamples on the CPU, which saves bandwidth but can lower the frame rate
    #[arg(long, default_value_t = 1.0)]
    pub stream_scale: f64,
}

/// What a running instance records for `status` and `stop`.
#[derive(Debug, Serialize, Deserialize)]
struct Instance {
    pid: u32,
    output: String,
    mode: String,
    position: (i32, i32),
    url: String,
}

fn state_dir() -> Result<PathBuf> {
    let base = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
    Ok(PathBuf::from(base).join("ghost-display"))
}

/// Removes the state file on drop.
struct StateFile(PathBuf);

impl StateFile {
    fn create(dir: &Path, instance: &Instance) -> Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        let path = dir.join(format!("{}.json", instance.pid));
        // Holds the access token, so keep it private.
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)?;
        file.write_all(&serde_json::to_vec(instance)?)?;
        Ok(Self(path))
    }
}

impl Drop for StateFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Is this `stat` line from a ghost-display that is still running? A zombie
/// has exited and merely awaits its parent.
fn stat_is_running_ghost(stat: &str) -> bool {
    stat.split_once(" (ghost-display) ")
        .is_some_and(|(_, rest)| !rest.starts_with(['Z', 'X']))
}

fn is_ghost_process(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| stat_is_running_ghost(&s))
}

/// Reads live instances, deleting state left behind by dead ones.
fn instances(dir: &Path) -> Result<Vec<Instance>> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut live = Vec::new();
    for entry in entries {
        let path = entry?.path();
        let instance = fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Instance>(&b).ok());
        match instance {
            Some(i) if is_ghost_process(i.pid) => live.push(i),
            _ => {
                let _ = fs::remove_file(path);
            }
        }
    }
    live.sort_by_key(|i| i.pid);
    Ok(live)
}

pub async fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Start(args) => start(args).await,
        Command::Presets => {
            list_presets();
            Ok(())
        }
        Command::Probe => probe().await,
        Command::Stop => stop().await,
        Command::Status => status(),
    }
}

fn list_presets() {
    println!(
        "{:<15} {:>11} {:>5} {:>11} {:>4}",
        "PRESET", "LOGICAL", "SCALE", "PIXELS", "HZ"
    );
    for p in presets::PRESETS {
        if p.width == 0 {
            println!("{:<15} {}", p.name, p.description);
            continue;
        }
        let px = |v: u32| (f64::from(v) * p.scale).round() as u32;
        println!(
            "{:<15} {:>11} {:>5} {:>11} {:>4}   {}",
            p.name,
            format!("{}x{}", p.width, p.height),
            p.scale,
            format!("{}x{}", px(p.width), px(p.height)),
            p.refresh,
            p.description
        );
    }
}

async fn probe() -> Result<()> {
    let p = encoder::probe().await;
    let list = |v: &[String]| {
        if v.is_empty() {
            "none".to_owned()
        } else {
            v.join(", ")
        }
    };
    println!("GPU:       {}", list(&p.gpus));
    println!("Encoders:");
    for name in encoder::KNOWN_ENCODERS {
        let state = if p.working.contains(&name) {
            "works"
        } else if p.listed.contains(&name) {
            "listed, but a test encode failed"
        } else {
            "not available"
        };
        println!("  {name:<12} {state}");
    }
    println!(
        "Streaming: JPEG{}",
        p.h264()
            .map(|e| format!(" and H.264 ({})", e.name()))
            .unwrap_or_default()
    );
    println!("Tools:");
    for (tool, found) in &p.tools {
        println!("  {tool:<12} {}", if *found { "found" } else { "missing" });
    }
    match Hyprland::new().monitors() {
        Ok(monitors) => {
            println!("Monitors:");
            for m in monitors {
                let r = m.rect();
                println!(
                    "  {:<12} {}x{} at {},{}",
                    m.name, r.width, r.height, r.x, r.y
                );
            }
        }
        Err(e) => println!("Monitors:  unavailable ({e:#})"),
    }
    Ok(())
}

fn ufw_active() -> bool {
    std::process::Command::new("systemctl")
        .args(["is-active", "--quiet", "ufw"])
        .status()
        .is_ok_and(|s| s.success())
}

async fn start(args: StartArgs) -> Result<()> {
    let spec = DisplaySpec::resolve(
        &args.preset,
        Overrides {
            width: args.width,
            height: args.height,
            scale: args.scale,
            refresh: args.fps,
            orientation: args.orientation,
        },
    )?;
    let (pw, ph) = spec.physical();
    let stream_scale = args.stream_scale;
    if !(0.1..=1.0).contains(&stream_scale) {
        bail!("--stream-scale must be between 0.1 and 1.0");
    }

    let probe = encoder::probe().await;
    for tool in ["hyprctl", "grim"] {
        if !probe.has_tool(tool) {
            bail!("`{tool}` is required but was not found on PATH");
        }
    }
    let h264 = probe.h264().filter(|_| !args.no_h264);
    if !probe.has_tool("wtype") {
        eprintln!("warning: `wtype` not found; keyboard input will not work");
    }

    // Install handlers before creating anything, so no signal can kill us
    // while the headless output exists.
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;

    // Bind first: a busy port must not leave a monitor behind.
    let listener = tokio::net::TcpListener::bind(SocketAddr::new(args.bind, args.port))
        .await
        .with_context(|| format!("cannot listen on {}:{}", args.bind, args.port))?;
    let port = listener.local_addr()?.port();

    let hypr = Hyprland::new();
    for name in hypr.reap_stale(is_ghost_process)? {
        eprintln!("removed stale output {name}");
    }
    let rects: Vec<_> = hypr.monitors()?.iter().map(|m| m.rect()).collect();
    let (x, y) = presets::place(&rects, spec.width as i32, spec.height as i32, args.pos);

    let pid = std::process::id();
    let guard = hypr.create_headless(&format!("{}{pid}", hyprland::OUTPUT_PREFIX))?;
    hypr.configure_output(guard.name(), &spec, x, y)?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let monitor = hypr
        .monitors()?
        .into_iter()
        .find(|m| m.name == guard.name())
        .ok_or_else(|| anyhow!("virtual display disappeared"))?;
    // Hyprland may adjust a scale or position it cannot honour exactly.
    if (monitor.width, monitor.height) != (pw as i32, ph as i32) {
        bail!(
            "Hyprland set {}x{} instead of {pw}x{ph}; check your config and `hyprctl configerrors`",
            monitor.width,
            monitor.height
        );
    }
    let rect = monitor.rect();

    let target = Target {
        x: rect.x,
        y: rect.y,
        width: rect.width,
        height: rect.height,
    };
    let (injector, warning) = Injector::new(hypr.clone(), guard.name(), target);
    if let Some(w) = warning {
        eprintln!(
            "warning: virtual pointer unavailable ({w}); falling back to hyprctl{}",
            if probe.has_tool("ydotool") {
                " + ydotool"
            } else {
                " (moving only: install ydotool to click)"
            }
        );
    }
    let (input_tx, input_rx) = mpsc::channel(256);
    let input_thread = input::spawn(injector, input_rx);

    let token = if args.no_auth {
        None
    } else {
        Some(qr::generate_token()?)
    };
    let ip = if args.bind.is_unspecified() {
        qr::lan_ip()
    } else {
        args.bind
    };
    let url = qr::pairing_url(ip, port, token.as_deref());

    let router = server::router(ServerConfig {
        token,
        fps: spec.refresh,
        h264,
        source: Arc::new(CaptureConfig {
            output: guard.name().to_owned(),
            grim_scale: monitor.scale * stream_scale,
            quality: args.quality,
        }),
        input: input_tx.clone(),
    });

    let _state = StateFile::create(
        &state_dir()?,
        &Instance {
            pid,
            output: guard.name().to_owned(),
            mode: spec.mode(),
            position: (rect.x, rect.y),
            url: url.clone(),
        },
    )?;

    println!(
        "\n{}: {}x{} logical, {} ({} of the current layout)",
        guard.name(),
        rect.width,
        rect.height,
        spec.mode(),
        format!("{:?}", args.pos).to_lowercase()
    );
    println!(
        "stream: JPEG{}",
        h264.map(|e| format!(" + H.264 ({})", e.name()))
            .unwrap_or_default()
    );
    println!("\n{}", qr::render(&url, std::io::stdout().is_terminal())?);
    println!("  {url}\n");
    if args.no_auth {
        println!("WARNING: authentication is off. Anyone on this network can watch and type.");
    }
    if !ip.is_loopback() && ufw_active() {
        println!("ufw is active. If the device cannot connect: sudo ufw allow {port}/tcp");
    }
    println!("Press Ctrl+C to stop and remove the virtual display.");

    let result = tokio::select! {
        r = axum::serve(listener, router) => r.context("server failed"),
        _ = interrupt.recv() => Ok(()),
        _ = terminate.recv() => Ok(()),
        _ = hangup.recv() => Ok(()),
    };

    // Release held buttons while the output still exists.
    if input_tx.send(InputCommand::Shutdown).await.is_ok() {
        let _ = input_thread.join();
    }
    drop(guard);
    result
}

async fn stop() -> Result<()> {
    let live = instances(&state_dir()?)?;
    for i in &live {
        let pid = libc::pid_t::try_from(i.pid).context("invalid pid in state file")?;
        // SAFETY: plain signal delivery to a positive pid we just verified.
        if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
            bail!("cannot stop pid {pid}: {}", std::io::Error::last_os_error());
        }
        for _ in 0..100 {
            if !is_ghost_process(i.pid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if is_ghost_process(i.pid) {
            bail!("pid {pid} did not exit");
        }
        println!("stopped {} (pid {pid})", i.output);
    }
    let reaped = Hyprland::new().reap_stale(is_ghost_process)?;
    for name in &reaped {
        println!("removed stale output {name}");
    }
    if live.is_empty() && reaped.is_empty() {
        println!("nothing to stop");
    }
    Ok(())
}

fn status() -> Result<()> {
    let live = instances(&state_dir()?)?;
    if live.is_empty() {
        println!("no virtual displays running");
    }
    for i in live {
        println!(
            "{}  pid {}  {}  at {},{}\n  {}",
            i.output, i.pid, i.mode, i.position.0, i.position.1, i.url
        );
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
        let cli = Cli::parse_from(["ghost-display", "start", "--pos", "left", "--no-auth"]);
        let Command::Start(a) = cli.command else {
            panic!("expected start");
        };
        assert_eq!((a.pos, a.port, a.no_auth), (Position::Left, 5920, true));
        assert_eq!(a.preset, "macbook-14");
    }

    #[test]
    fn zombies_are_not_running() {
        assert!(stat_is_running_ghost("7 (ghost-display) S 1 7"));
        assert!(!stat_is_running_ghost("7 (ghost-display) Z 1 7"));
        assert!(!stat_is_running_ghost("7 (bash) S 1 7"));
    }

    #[test]
    fn state_files_are_private_and_stale_ones_are_dropped() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("ghost-test-{}", qr::generate_token().unwrap()));
        let instance = Instance {
            pid: u32::MAX,
            output: "ghost-x".into(),
            mode: "1x1@1".into(),
            position: (0, 0),
            url: "u".into(),
        };
        let state = StateFile::create(&dir, &instance).unwrap();
        let mode = fs::metadata(&state.0).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(instances(&dir).unwrap().is_empty());
        assert!(!state.0.exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
