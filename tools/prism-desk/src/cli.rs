//! Command line interface and the read-only reporting subcommands.
//!
//! Nothing in `shaders`, `validate-shaders`, `telemetry` or `status` opens a
//! `/dev/hidraw*` node, so another lighting daemon is never disturbed.

use std::time::Duration;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use serde::Serialize;

use crate::{ambilight, audio_shm, shaders, telemetry, wayland_gpu};

#[derive(Parser, Debug)]
#[command(name = "prism-desk", version, about)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Render a reactive wallpaper on the Wayland background layer
    Run {
        /// Built-in or custom shader name
        #[arg(long, default_value = "nebula-pulse")]
        shader: String,
        /// `all` or a connector name such as DP-2, DP-3, HDMI-A-1
        #[arg(long, default_value = "all")]
        monitor: String,
        /// Frame rate ceiling (also capped by each monitor's refresh rate)
        #[arg(long, default_value_t = 144, value_parser = clap::value_parser!(u32).range(1..=360))]
        fps: u32,
        /// Render resolution as a fraction of native (0.25-1.0)
        #[arg(long, default_value_t = 1.0, value_parser = parse_scale)]
        render_scale: f32,
        /// Also drive the Alienware AW-ELC LEDs from the shader palette
        #[arg(long)]
        ambilight: bool,
    },
    /// List available shaders
    Shaders,
    /// Parse and type-check all built-in and custom WGSL shaders with naga
    ValidateShaders,
    /// Show live audio, GPU, AI and fullscreen signals
    Telemetry {
        #[arg(long)]
        json: bool,
    },
    /// Show what prism-desk can see on this machine
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Sweep the AW-ELC LEDs with a shader palette (writes to the hardware)
    AmbilightTest {
        #[arg(long, default_value = "nebula-pulse")]
        shader: String,
        #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u64).range(1..=60))]
        seconds: u64,
        /// Print the HID reports instead of opening the device
        #[arg(long)]
        dry_run: bool,
    },
}

fn parse_scale(s: &str) -> Result<f32, String> {
    let v: f32 = s.parse().map_err(|e| format!("{e}"))?;
    if (0.25..=1.0).contains(&v) {
        Ok(v)
    } else {
        Err("render scale must be between 0.25 and 1.0".into())
    }
}

pub fn dispatch(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Run {
            shader,
            monitor,
            fps,
            render_scale,
            ambilight,
        } => wayland_gpu::run(wayland_gpu::Options {
            shader,
            monitor,
            fps,
            render_scale,
            ambilight,
        }),
        Command::Shaders => list_shaders(),
        Command::ValidateShaders => validate_shaders(),
        Command::Telemetry { json } => show_telemetry(json),
        Command::Status { json } => show_status(json),
        Command::AmbilightTest {
            shader,
            seconds,
            dry_run,
        } => {
            let source = shaders::load(&shader)?;
            let info = shaders::validate(&source.wgsl)?;
            ambilight::test_sweep(&info.palette, Duration::from_secs(seconds), dry_run)
        }
    }
}

fn list_shaders() -> Result<()> {
    for s in shaders::BUILTIN {
        println!("{:<18} built-in  {}", s.name, s.description);
    }
    for (name, path) in shaders::custom_shaders() {
        println!("{:<18} custom    {}", name, path.display());
    }
    Ok(())
}

fn validate_shaders() -> Result<()> {
    let mut sources: Vec<(String, Result<String>)> = shaders::BUILTIN
        .iter()
        .map(|s| (s.name.to_string(), Ok(s.wgsl.to_string())))
        .collect();
    for (name, path) in shaders::custom_shaders() {
        let text = std::fs::read_to_string(&path).map_err(anyhow::Error::from);
        sources.push((format!("{name} (custom)"), text));
    }
    let total = sources.len();
    let mut failed = 0;
    for (name, text) in sources {
        match text.and_then(|t| shaders::validate(&t)) {
            Ok(info) => {
                let p = info.palette;
                println!(
                    "ok    {name:<28} palette {} {} {} beat {}",
                    hex(p.low),
                    hex(p.mid),
                    hex(p.high),
                    hex(p.beat)
                );
            }
            Err(e) => {
                failed += 1;
                println!("FAIL  {name:<28} {e:#}");
            }
        }
    }
    if failed > 0 {
        bail!("{failed} of {total} shaders failed validation");
    }
    println!("{total} shaders valid");
    Ok(())
}

fn hex(c: [f32; 3]) -> String {
    let [r, g, b] = ambilight::to_rgb8(c);
    format!("#{r:02x}{g:02x}{b:02x}")
}

#[derive(Serialize)]
struct TelemetryReport {
    audio: audio_shm::AudioReport,
    system: telemetry::Snapshot,
}

fn collect_telemetry() -> TelemetryReport {
    TelemetryReport {
        audio: audio_shm::sample(Duration::from_millis(250)),
        system: telemetry::Sampler::new().sample(),
    }
}

fn print_telemetry(r: &TelemetryReport) {
    let a = &r.audio;
    println!(
        "audio       {}  rms {:.2}  peak {:.2}  width {:.2}",
        if !a.shm_present {
            "no meter segment (idle waveform)"
        } else if a.live {
            "live"
        } else {
            "silent (idle waveform)"
        },
        a.frame.rms,
        a.frame.peak,
        a.frame.stereo_width
    );
    match &r.system.gpu {
        Some(g) => println!(
            "gpu         {}  {}%  {}",
            g.temp_c.map_or("?°C".into(), |t| format!("{t}°C")),
            g.util_percent.map_or("?".into(), |u| u.to_string()),
            g.power_w.map_or("? W".into(), |p| format!("{p:.1} W")),
        ),
        None => println!("gpu         NVML unavailable"),
    }
    let ai = &r.system.ai;
    println!(
        "ai          {}  connections {}  servers [{}]",
        if ai.active { "active" } else { "idle" },
        ai.connections,
        ai.servers.join(", ")
    );
    let f = &r.system.fullscreen;
    println!(
        "fullscreen  {}",
        if !f.hyprland {
            "unknown (Hyprland not reachable)".to_string()
        } else if f.focused {
            "focused window is fullscreen: rendering would pause".to_string()
        } else if f.monitors.is_empty() {
            "none".to_string()
        } else {
            format!("on {}", f.monitors.join(", "))
        }
    );
}

fn show_telemetry(json: bool) -> Result<()> {
    let report = collect_telemetry();
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_telemetry(&report);
    }
    Ok(())
}

#[derive(Serialize)]
struct StatusReport {
    version: &'static str,
    wayland_display: Option<String>,
    monitors: Vec<telemetry::Monitor>,
    awelc_device: Option<String>,
    aurora_glow_running: bool,
    renderer_pids: Vec<u32>,
    custom_shader_dir: String,
    #[serde(flatten)]
    telemetry: TelemetryReport,
}

fn show_status(json: bool) -> Result<()> {
    let report = StatusReport {
        version: env!("CARGO_PKG_VERSION"),
        wayland_display: std::env::var("WAYLAND_DISPLAY").ok(),
        monitors: telemetry::monitors(),
        awelc_device: ambilight::find_device().map(|p| p.display().to_string()),
        aurora_glow_running: telemetry::process_running("aurora-glow"),
        renderer_pids: telemetry::renderer_pids(),
        custom_shader_dir: shaders::custom_dir().display().to_string(),
        telemetry: collect_telemetry(),
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    println!("prism-desk  {}", report.version);
    println!(
        "wayland     {}",
        report.wayland_display.as_deref().unwrap_or("not set")
    );
    for m in &report.monitors {
        println!(
            "monitor     {}  {}x{} @ {:.0} Hz",
            m.name, m.width, m.height, m.refresh
        );
    }
    println!(
        "aw-elc      {}",
        report.awelc_device.as_deref().unwrap_or("not found")
    );
    println!(
        "aurora-glow {}",
        if report.aurora_glow_running {
            "running"
        } else {
            "not running"
        }
    );
    if report.renderer_pids.is_empty() {
        println!("renderer    not running");
    } else {
        println!("renderer    pid {:?}", report.renderer_pids);
    }
    println!("shaders     {}", report.custom_shader_dir);
    print_telemetry(&report.telemetry);
    Ok(())
}
