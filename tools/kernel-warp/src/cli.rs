//! Command line interface.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand, ValueEnum};
use serde::Serialize;

use crate::bpf_loader::{
    BpfObject, Class, EMBEDDED_OBJECT, HIST_MAP, KwConfig, OPS_MAP, REQUIRED_PROGRAMS, STATS_MAP,
    Tuning,
};
use crate::telemetry::{self, PIN_DIR, SchedExtStatus};
use crate::topology::{CoreKind, Topology, format_cpu_list};
use crate::tui;

#[derive(Parser)]
#[command(version, about = "Hybrid-CPU aware sched_ext scheduler")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show detected P-cores, E-cores and SMT siblings
    Topology {
        #[arg(long)]
        json: bool,
    },
    /// Show sched_ext state, utilisation and scheduler statistics
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Validate the BPF object without attaching it (safe next to a live scheduler)
    Verify {
        /// Check this object file instead of the embedded one
        #[arg(long, value_name = "FILE")]
        object: Option<PathBuf>,
    },
    /// Load and attach the scheduler until interrupted (needs root)
    Run {
        #[arg(long, value_enum, default_value_t = Profile::Balanced)]
        profile: Profile,
        /// Override a process classification; repeatable
        #[arg(long = "class", value_name = "COMM=audio|interactive|background", value_parser = parse_class_rule)]
        classes: Vec<(String, Class)>,
    },
    /// Live hybrid-core dashboard
    Top,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Profile {
    /// Audio production: shortest slices, SMT siblings protected
    Studio,
    /// Games: longer interactive slices, SMT siblings protected
    Game,
    /// Desktop: throughput-friendly, background overflows freely
    Balanced,
}

impl Profile {
    fn tuning(self) -> Tuning {
        match self {
            Profile::Studio => Tuning {
                slice_us: [3_000, 4_000, 8_000],
                starve_ms: 40,
                strict_overflow: true,
                preempt_interactive: true,
            },
            Profile::Game => Tuning {
                slice_us: [3_000, 8_000, 6_000],
                starve_ms: 60,
                strict_overflow: true,
                preempt_interactive: true,
            },
            Profile::Balanced => Tuning {
                slice_us: [4_000, 6_000, 15_000],
                starve_ms: 30,
                strict_overflow: false,
                preempt_interactive: false,
            },
        }
    }
}

/// Built-in classification by process name (at most 15 bytes, as in `comm`).
fn default_classes() -> impl Iterator<Item = (&'static str, Class)> {
    const AUDIO: &[&str] = &[
        "pipewire",
        "pipewire-pulse",
        "wireplumber",
        "pulseaudio",
        "jackd",
        "jackdbus",
        "qjackctl",
        "carla",
        "ardour",
        "reaper",
        "bitwig-studio",
        "BitwigStudio",
        "BitwigAudioEngi",
        "renoise",
        "easyeffects",
    ];
    const INTERACTIVE: &[&str] = &[
        "Hyprland",
        "Xwayland",
        "gamescope",
        "gamescope-wl",
        "steam",
        "wineserver",
        "wine-preloader",
        "wine64-preloade",
    ];
    const BACKGROUND: &[&str] = &[
        "cargo",
        "rustc",
        "sccache",
        "cc1",
        "cc1plus",
        "gcc",
        "g++",
        "clang",
        "clang++",
        "ld",
        "ld.lld",
        "lld",
        "mold",
        "as",
        "make",
        "ninja",
        "cmake",
        "makepkg",
        "pacman",
        "zstd",
        "xz",
        "ffmpeg",
        "updatedb",
        "chromium",
        "chrome",
        "brave",
        "firefox",
        "librewolf",
        "zen-bin",
        "Web Content",
        "Isolated Web Co",
        "WebExtensions",
    ];
    let tag = |names: &'static [&'static str], class| names.iter().map(move |&n| (n, class));
    tag(AUDIO, Class::AudioRt)
        .chain(tag(INTERACTIVE, Class::Interactive))
        .chain(tag(BACKGROUND, Class::Background))
}

fn parse_class_rule(rule: &str) -> Result<(String, Class), String> {
    let (comm, class) = rule
        .rsplit_once('=')
        .ok_or("expected COMM=audio|interactive|background")?;
    if comm.is_empty() {
        return Err("process name is empty".into());
    }
    let class = match class {
        "audio" => Class::AudioRt,
        "interactive" => Class::Interactive,
        "background" => Class::Background,
        other => return Err(format!("unknown class {other:?}")),
    };
    Ok((comm.to_owned(), class))
}

pub fn run() -> Result<()> {
    match Cli::parse().command {
        Command::Topology { json } => topology(json),
        Command::Status { json } => status(json),
        Command::Verify { object } => verify(object.as_deref()),
        Command::Run { profile, classes } => run_scheduler(profile, &classes),
        Command::Top => tui::run(),
    }
}

fn topology(json: bool) -> Result<()> {
    let t = Topology::detect()?;
    if json {
        println!("{}", serde_json::to_string_pretty(&t)?);
        return Ok(());
    }
    let source = serde_json::to_value(t.source)?;
    println!(
        "{} CPU topology (detected via {})",
        if t.is_hybrid() {
            "Hybrid"
        } else {
            "Homogeneous"
        },
        source.as_str().unwrap_or("unknown")
    );
    for (label, kind) in [
        ("P-cores", CoreKind::Performance),
        ("E-cores", CoreKind::Efficiency),
    ] {
        let ids = t.ids_of(kind);
        if ids.is_empty() {
            continue;
        }
        let freq = t
            .cpus
            .iter()
            .filter(|c| c.kind == kind)
            .filter_map(|c| c.max_freq_khz)
            .max()
            .map_or(String::new(), |f| {
                format!(", up to {:.2} GHz", f as f64 / 1e6)
            });
        println!(
            "  {label}: CPUs {} ({} logical, {} physical{freq})",
            format_cpu_list(&ids),
            ids.len(),
            t.physical_cores(kind),
        );
    }
    let pairs: Vec<String> = t
        .cpus
        .iter()
        .filter(|c| c.thread_siblings.len() > 1 && c.thread_siblings.first() == Some(&c.id))
        .map(|c| format_cpu_list(&c.thread_siblings))
        .collect();
    if pairs.is_empty() {
        println!("  SMT:     none");
    } else {
        println!("  SMT:     {}", pairs.join(" | "));
    }
    Ok(())
}

#[derive(Serialize)]
struct StatusReport {
    sched_ext: SchedExtStatus,
    p_core_utilization: Option<f64>,
    e_core_utilization: Option<f64>,
    scheduler: Option<telemetry::Snapshot>,
    scheduler_error: Option<String>,
}

fn status(json: bool) -> Result<()> {
    let t = Topology::detect()?;
    let before = telemetry::read_cpu_times()?;
    std::thread::sleep(Duration::from_millis(250));
    let util = telemetry::utilization(&before, &telemetry::read_cpu_times()?);

    let sched_ext = SchedExtStatus::read();
    let (scheduler, scheduler_error) = match telemetry::read_snapshot(&sched_ext) {
        Ok(s) => (s, None),
        Err(e) => (None, Some(e.to_string())),
    };
    let report = StatusReport {
        p_core_utilization: telemetry::mean_utilization(&util, &t.ids_of(CoreKind::Performance)),
        e_core_utilization: telemetry::mean_utilization(&util, &t.ids_of(CoreKind::Efficiency)),
        sched_ext,
        scheduler,
        scheduler_error,
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    let s = &report.sched_ext;
    if !s.supported {
        println!("sched_ext: not supported by this kernel");
    } else {
        println!("sched_ext:   {}", s.state.as_deref().unwrap_or("unknown"));
        println!("active ops:  {}", s.ops.as_deref().unwrap_or("(none)"));
        if let Some(n) = s.nr_rejected {
            println!("nr_rejected: {n}");
        }
        if let Some(n) = s.enable_seq {
            println!("enable_seq:  {n}");
        }
    }
    if let Some(u) = report.p_core_utilization {
        println!("P-core load: {u:.1}%");
    }
    if let Some(u) = report.e_core_utilization {
        println!("E-core load: {u:.1}%");
    }
    match (&report.scheduler, &report.scheduler_error) {
        (Some(snapshot), _) => {
            println!("wake-to-run latency (us):");
            for l in &snapshot.latency {
                println!(
                    "  {:<12} samples {:>10}  avg {:>8.1}  p50 <{:<6} p99 <{:<6} max {}",
                    l.class, l.samples, l.avg_us, l.p50_us, l.p99_us, l.max_us
                );
            }
        }
        (None, Some(e)) => println!("scheduler stats unavailable ({e}); try with sudo"),
        (None, None) => println!("kernel-warp is not the active scheduler"),
    }
    Ok(())
}

fn is_root() -> bool {
    // SAFETY: geteuid cannot fail.
    unsafe { libc::geteuid() == 0 }
}

fn verify(path: Option<&Path>) -> Result<()> {
    let bytes = match path {
        Some(p) => fs::read(p).with_context(|| format!("cannot read {}", p.display()))?,
        None => EMBEDDED_OBJECT.to_vec(),
    };
    let before = SchedExtStatus::read();
    let mut object = BpfObject::open(&bytes)?;

    let programs = object.programs();
    println!("[ok] opened object ({} bytes)", bytes.len());
    for p in &programs {
        println!(
            "     program {:<14} {:<24} {:>5} insns",
            p.name, p.section, p.instructions
        );
    }
    for name in REQUIRED_PROGRAMS {
        ensure!(
            programs.iter().any(|p| p.name == name),
            "object is missing program {name}"
        );
    }
    let maps = object.maps();
    for m in &maps {
        println!(
            "     map     {:<22} type {:>2}  key {:>3}  value {:>5}  entries {}",
            m.name, m.map_type, m.key_size, m.value_size, m.max_entries
        );
    }
    ensure!(
        maps.iter().any(|m| m.name == OPS_MAP),
        "object is missing the struct_ops map"
    );

    let topology = Topology::detect()?;
    let cfg = KwConfig::new(&topology, &Profile::Balanced.tuning())?;
    object.set_config(&cfg)?;
    println!(
        "[ok] .rodata configured for {} CPUs ({} E-core threads)",
        cfg.nr_cpus, cfg.nr_ecores
    );

    let report = object.check_kernel_btf()?;
    println!(
        "[ok] kernel BTF provides all {} kfuncs and {} sched_ext_ops members",
        report.kfuncs.len(),
        report.ops_members
    );

    let verified = is_root();
    if verified {
        object.load()?;
        println!("[ok] kernel verifier accepted every program (loaded, NOT attached)");
    } else {
        println!("[skip] kernel verifier needs root: sudo kernel-warp verify");
    }
    drop(object);

    let after = SchedExtStatus::read();
    ensure!(
        before.ops == after.ops && before.enable_seq == after.enable_seq,
        "active sched_ext scheduler changed during verification"
    );
    println!(
        "[ok] active scheduler untouched: {}",
        after.ops.as_deref().unwrap_or("(none)")
    );
    println!(
        "{}",
        if verified {
            "PASS: full verification"
        } else {
            "PASS (partial): static checks only"
        }
    );
    Ok(())
}

/// Removes the bpffs pins when the scheduler exits.
struct Pins;

impl Pins {
    fn create(object: &BpfObject) -> Result<Self> {
        fs::create_dir_all(PIN_DIR).with_context(|| format!("cannot create {PIN_DIR}"))?;
        let guard = Pins;
        for name in [STATS_MAP, HIST_MAP] {
            let path = Path::new(PIN_DIR).join(name);
            // A previous instance that was SIGKILLed leaves stale pins.
            let _ = fs::remove_file(&path);
            object.pin_map(name, &path)?;
        }
        Ok(guard)
    }
}

impl Drop for Pins {
    fn drop(&mut self) {
        for name in [STATS_MAP, HIST_MAP] {
            let _ = fs::remove_file(Path::new(PIN_DIR).join(name));
        }
        let _ = fs::remove_dir(PIN_DIR);
    }
}

fn run_scheduler(profile: Profile, overrides: &[(String, Class)]) -> Result<()> {
    ensure!(is_root(), "`run` needs root: sudo kernel-warp run");
    let status = SchedExtStatus::read();
    ensure!(status.supported, "this kernel has no sched_ext support");
    if status.is_busy() {
        bail!(
            "sched_ext scheduler `{}` is already active; kernel-warp will not replace it.\n\
             Stop that scheduler yourself, then run this again.",
            status.ops.as_deref().unwrap_or("unknown")
        );
    }

    let topology = Topology::detect()?;
    let cfg = KwConfig::new(&topology, &profile.tuning())?;
    let mut object = BpfObject::open(EMBEDDED_OBJECT)?;
    object.set_config(&cfg)?;
    object.load()?;
    for (comm, class) in default_classes() {
        object.set_class(comm, class)?;
    }
    for (comm, class) in overrides {
        object.set_class(comm, *class)?;
    }

    // Install the handler before attaching so no signal can slip past it.
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    ctrlc::set_handler(move || flag.store(true, Ordering::SeqCst))
        .context("cannot install signal handler")?;

    let link = object.attach()?;
    let pins = Pins::create(&object)
        .inspect_err(|e| eprintln!("warning: statistics will not be visible: {e:#}"))
        .ok();
    println!(
        "kernel-warp attached ({} profile, P-cores {}, E-cores {}). Ctrl-C to detach.",
        profile
            .to_possible_value()
            .map_or_else(String::new, |v| v.get_name().to_owned()),
        format_cpu_list(&topology.ids_of(CoreKind::Performance)),
        if topology.is_hybrid() {
            format_cpu_list(&topology.ids_of(CoreKind::Efficiency))
        } else {
            "none".into()
        },
    );

    let mut ejected = None;
    while !stop.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(200));
        if let Some(info) = object.exit_info()? {
            ejected = Some(info);
            break;
        }
    }

    drop(pins);
    drop(link);
    match ejected {
        Some(info) => bail!(
            "kernel ejected the scheduler (kind {}, code {}): {} {}",
            info.kind,
            info.exit_code,
            info.reason,
            info.message
        ),
        None => {
            println!("kernel-warp detached; default scheduler restored.");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bpf_loader::COMM_LEN;
    use clap::CommandFactory;
    use std::collections::HashSet;

    #[test]
    fn cli_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn default_class_names_fit_comm_and_are_unique() {
        let mut seen = HashSet::new();
        for (name, _) in default_classes() {
            assert!(name.len() < COMM_LEN, "{name} would be truncated");
            assert!(seen.insert(name), "{name} listed twice");
        }
    }

    #[test]
    fn class_rules_parse() {
        assert_eq!(
            parse_class_rule("mpv=audio"),
            Ok(("mpv".into(), Class::AudioRt))
        );
        assert!(parse_class_rule("mpv").is_err());
        assert!(parse_class_rule("=audio").is_err());
        assert!(parse_class_rule("mpv=fast").is_err());
    }

    #[test]
    fn strict_profiles_protect_smt_siblings() {
        assert!(Profile::Studio.tuning().strict_overflow);
        assert!(Profile::Game.tuning().strict_overflow);
        assert!(!Profile::Balanced.tuning().strict_overflow);
    }
}
