//! Command-line interface.

use std::fs;
use std::path::PathBuf;

use anyhow::{ensure, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use sonar_room_ladspa::shm::{self, Shm};
use sonar_room_ladspa::MAX_TAPS;

use crate::autoeq::ParametricEq;
use crate::fir::{self, SAMPLE_RATE};
use crate::measure;
use crate::pipewire::{self, Graph, SINK_NAME};
use crate::plot;
use crate::profile::{validate_name, Profile, Source, Store};
use crate::sweep::{self, CorrectionOptions, Curve, Sweep, Target};
use crate::watcher;
use crate::wav;

#[derive(Parser)]
#[command(version, about = "Room and headphone correction for PipeWire")]
pub struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List, load or remove correction profiles
    #[command(subcommand)]
    Profile(ProfileCommand),
    /// Plot a profile's frequency response and list its filters
    Curve { name: String },
    /// Import an AutoEQ ParametricEQ.txt file as a profile
    ImportAutoeq {
        path: PathBuf,
        #[arg(long)]
        name: String,
        /// Replace an existing profile
        #[arg(long)]
        force: bool,
    },
    /// Write a profile's impulse response as a 32-bit float stereo WAV
    ExportIr { profile: String, wav_path: PathBuf },
    /// Measure your speakers with a microphone and build a correction profile
    Measure(MeasureArgs),
    /// Switch profiles automatically when the output device changes
    Daemon {
        /// Load the profile for the current device and exit
        #[arg(long)]
        once: bool,
    },
    /// Write the PipeWire filter-chain configuration
    InstallPipewire {
        /// Hardware sink to play into (default: the one behind the default sink)
        #[arg(long, conflicts_with = "follow")]
        target: Option<String>,
        /// Do not pin an output; let the session manager route it
        #[arg(long)]
        follow: bool,
        /// Plugin location
        #[arg(long)]
        plugin: Option<PathBuf>,
        /// Overwrite an existing configuration file
        #[arg(long)]
        force: bool,
        /// Print the configuration without writing it
        #[arg(long)]
        dry_run: bool,
    },
    /// Turn correction off or on without unloading it
    Bypass { state: Switch },
    /// Set the wet/dry mix in percent (100 = fully corrected)
    Mix {
        #[arg(value_parser = clap::value_parser!(u8).range(0..=100))]
        percent: u8,
    },
    /// Show the loaded filter, devices and installation
    Status,
}

#[derive(Clone, Copy, ValueEnum)]
enum Switch {
    On,
    Off,
}

#[derive(Subcommand)]
enum ProfileCommand {
    List,
    Set { name: String },
    Remove { name: String },
}

#[derive(clap::Args)]
struct MeasureArgs {
    /// Name of the profile to create
    #[arg(long, default_value = "room")]
    name: String,
    /// Sink to play the sweep on
    #[arg(long)]
    output: Option<String>,
    /// Microphone source
    #[arg(long)]
    input: Option<String>,
    /// Target curve: `flat`, `house` or a file of `Hz dB` lines
    #[arg(long, default_value = "house")]
    target: String,
    /// Microphone calibration file (`Hz dB` lines)
    #[arg(long)]
    mic_cal: Option<PathBuf>,
    /// Sweep length
    #[arg(long, default_value_t = 6.0)]
    seconds: f64,
    /// Sweep level in dBFS
    #[arg(long, default_value_t = -12.0, allow_negative_numbers = true)]
    level_db: f64,
    /// Lowest frequency to correct
    #[arg(long, default_value_t = 20.0)]
    f_min: f64,
    /// Highest frequency to correct (try 500 to only treat room modes)
    #[arg(long, default_value_t = 20_000.0)]
    f_max: f64,
    /// Analyse existing recordings (left, right) of the sweep instead
    #[arg(long, num_args = 2, value_names = ["LEFT", "RIGHT"])]
    recording: Option<Vec<PathBuf>>,
    /// Write the sweep to a WAV file, for use with another recorder, and exit
    #[arg(long, value_name = "WAV")]
    write_sweep: Option<PathBuf>,
    /// Load the new profile when done
    #[arg(long)]
    apply: bool,
    /// Replace an existing profile
    #[arg(long)]
    force: bool,
}

impl Cli {
    pub fn run(self) -> Result<()> {
        let store = Store::open()?;
        match self.command {
            Command::Profile(ProfileCommand::List) => list(&store),
            Command::Profile(ProfileCommand::Set { name }) => {
                let c = store.activate(&name)?;
                println!(
                    "Loaded {name}: {} taps, preamp {:.1} dB",
                    c.left.len(),
                    c.preamp_db
                );
                Ok(())
            }
            Command::Profile(ProfileCommand::Remove { name }) => store.remove(&name),
            Command::Curve { name } => curve(&store, &name),
            Command::ImportAutoeq { path, name, force } => {
                let text = fs::read_to_string(&path)
                    .with_context(|| format!("reading {}", path.display()))?;
                let eq = ParametricEq::parse(&text)?;
                let count = eq.filters.len();
                store.save(
                    &Profile {
                        name: name.clone(),
                        description: format!("Imported from {}", path.display()),
                        provenance: "AutoEQ import".into(),
                        source: Source::Parametric(eq),
                    },
                    force,
                )?;
                println!("Imported {count} filters as profile {name:?}");
                Ok(())
            }
            Command::ExportIr { profile, wav_path } => {
                let c = store.get(&profile)?.compile()?;
                wav::write(&wav_path, SAMPLE_RATE, &[&c.left, &c.right])?;
                println!(
                    "Wrote {} taps at {SAMPLE_RATE} Hz to {}",
                    c.left.len(),
                    wav_path.display()
                );
                Ok(())
            }
            Command::Measure(args) => measure_command(&store, args),
            Command::Daemon { once: true } => watcher::apply_once(),
            Command::Daemon { once: false } => watcher::run(),
            Command::InstallPipewire {
                target,
                follow,
                plugin,
                force,
                dry_run,
            } => install(target, follow, plugin, force, dry_run),
            Command::Bypass { state } => {
                update_mix(&store, |s| s.bypass = matches!(state, Switch::On))
            }
            Command::Mix { percent } => update_mix(&store, |s| s.wet = f32::from(percent) / 100.0),
            Command::Status => status(&store),
        }
    }
}

fn update_mix(store: &Store, change: impl FnOnce(&mut crate::profile::State)) -> Result<()> {
    let mut state = store.state()?;
    change(&mut state);
    crate::profile::open_shm()?.set_mix(state.mix())?;
    store.save_state(&state)?;
    println!(
        "bypass {}, wet {:.0}%",
        if state.bypass { "on" } else { "off" },
        state.wet * 100.0
    );
    Ok(())
}

fn list(store: &Store) -> Result<()> {
    let active = store.state()?.profile;
    for name in store.names() {
        let marker = if name == active { '*' } else { ' ' };
        match store.get(&name) {
            Ok(p) => println!(
                "{marker} {name:<24} {}\n{:27}{}",
                p.description, "", p.provenance
            ),
            Err(e) => println!("{marker} {name:<24} unreadable: {e}"),
        }
    }
    Ok(())
}

fn curve(store: &Store, name: &str) -> Result<()> {
    let p = store.get(name)?;
    let c = p.compile()?;
    // Show the correction itself; the headroom preamp is only a level shift.
    let response = |h: &[f32]| -> Vec<f64> {
        fir::magnitude_db(h)
            .iter()
            .map(|v| v - c.preamp_db)
            .collect()
    };
    println!("{} ({})", p.description, p.name);
    println!("{}", p.provenance);
    println!(
        "Correction curve; preamp {:.1} dB keeps it below full scale\n",
        c.preamp_db
    );
    let stereo = c.left != c.right;
    let left = response(&c.left);
    let right = stereo.then(|| response(&c.right));
    print!("{}", plot::render(&left, right.as_deref()));
    if stereo {
        println!("        * left   + right   # both");
    }
    match &p.source {
        Source::Parametric(eq) if !eq.filters.is_empty() => {
            println!("\n  #  Type        Fc (Hz)   Gain (dB)       Q");
            for (i, f) in eq.filters.iter().enumerate() {
                println!(
                    "{:>3}  {:<4} {:>14.0} {:>11.1} {:>7.2}",
                    i + 1,
                    f.kind.code(),
                    f.fc,
                    f.gain_db,
                    f.q
                );
            }
        }
        Source::Parametric(_) => println!("\nNo filters (flat)."),
        Source::Fir { left, .. } => println!("\nMeasured FIR correction, {} taps.", left.len()),
    }
    Ok(())
}

fn measure_command(store: &Store, args: MeasureArgs) -> Result<()> {
    ensure!(
        (1.0..=60.0).contains(&args.seconds),
        "--seconds must be between 1 and 60"
    );
    let sweep = Sweep {
        seconds: args.seconds,
        ..Sweep::default()
    };
    if let Some(path) = args.write_sweep {
        let gain = fir::db_to_gain(args.level_db.min(-3.0));
        let x: Vec<f32> = sweep.signal().iter().map(|&v| (v * gain) as f32).collect();
        wav::write(&path, SAMPLE_RATE, &[&x])?;
        println!("Wrote sweep to {}", path.display());
        return Ok(());
    }
    validate_name(&args.name)?;
    let read_curve = |path: &str| -> Result<Curve> {
        Curve::parse(&fs::read_to_string(path).with_context(|| format!("reading {path}"))?)
    };
    let options = CorrectionOptions {
        target: match args.target.as_str() {
            "flat" => Target::Flat,
            "house" => Target::House,
            path => Target::Custom(read_curve(path)?),
        },
        mic_calibration: args
            .mic_cal
            .as_ref()
            .map(|p| read_curve(&p.to_string_lossy()))
            .transpose()?,
        f_min: args.f_min,
        f_max: args.f_max,
        taps: MAX_TAPS,
        ..CorrectionOptions::default()
    };
    // Fail before making noise if the result could not be saved.
    ensure!(
        args.force || store.get(&args.name).is_err(),
        "profile {:?} already exists (use --force)",
        args.name
    );

    let recordings = match &args.recording {
        Some(paths) => {
            let load = |p: &PathBuf| -> Result<Vec<f32>> {
                let mut w = wav::read(p)?;
                ensure!(
                    w.sample_rate == SAMPLE_RATE,
                    "{} must be {SAMPLE_RATE} Hz",
                    p.display()
                );
                Ok(w.channels.swap_remove(0))
            };
            [load(&paths[0])?, load(&paths[1])?]
        }
        None => {
            let devices = measure::resolve_devices(args.output, args.input)?;
            println!("Output: {}\nInput:  {}", devices.output, devices.input);
            println!(
                "A loud sweep ({:.0} dBFS) starts in 5 s. Take headphones off your ears, \
                 place the mic at the listening position. Ctrl-C aborts.",
                args.level_db.min(-3.0)
            );
            std::thread::sleep(std::time::Duration::from_secs(5));
            measure::capture(&devices, &sweep, args.level_db)?
        }
    };

    let left = sweep::transfer_magnitude(&recordings[0], &sweep)?;
    let right = sweep::transfer_magnitude(&recordings[1], &sweep)?;
    let c = sweep::correction([&left, &right], &options)?;
    println!(
        "Corrected from {:.0} Hz (L) / {:.0} Hz (R), preamp {:.1} dB",
        c.low_limit_hz[0], c.low_limit_hz[1], c.preamp_db
    );
    store.save(
        &Profile {
            name: args.name.clone(),
            description: "Measured room correction".into(),
            provenance: format!("sweep measurement, target {}", args.target),
            source: Source::Fir {
                sample_rate: SAMPLE_RATE,
                preamp_db: c.preamp_db,
                left: c.left,
                right: c.right,
            },
        },
        args.force,
    )?;
    curve(store, &args.name)?;
    if args.apply {
        store.activate(&args.name)?;
        println!("Loaded {}", args.name);
    } else {
        println!(
            "Load it with `sonar-room profile set {}`. To have the daemon pick it, add a \
             [[rule]] to ~/.config/sonar-room/config.toml.",
            args.name
        );
    }
    Ok(())
}

fn install(
    target: Option<String>,
    follow: bool,
    plugin: Option<PathBuf>,
    force: bool,
    dry_run: bool,
) -> Result<()> {
    let plugin = match plugin {
        Some(p) => p,
        None => pipewire::default_plugin_path()?,
    };
    ensure!(
        plugin.is_absolute() && plugin.is_file(),
        "plugin not found at {} (build it, copy it there, or pass --plugin)",
        plugin.display()
    );
    let target = match (target, follow) {
        (_, true) => None,
        (Some(t), _) => Some(t),
        (None, false) => {
            let graph = Graph::query()?;
            let sink = graph
                .hardware_behind(&graph.default_sink)
                .context("no hardware sink behind the default; pass --target or --follow")?;
            Some(sink.name.clone())
        }
    };
    let config = pipewire::render_config(&plugin, target.as_deref())?;
    let path = pipewire::config_path()?;
    if dry_run {
        println!("# would write {}\n{config}", path.display());
        return Ok(());
    }
    ensure!(
        force || !path.exists(),
        "{} already exists (use --force to replace it)",
        path.display()
    );
    fs::create_dir_all(path.parent().context("no parent directory")?)?;
    fs::write(&path, config)?;
    println!("Wrote {}", path.display());
    match target {
        Some(t) => println!("Output pinned to {t}"),
        None => println!("Output follows session-manager routing"),
    }
    println!(
        "Activate with:  systemctl --user restart pipewire pipewire-pulse wireplumber\n\
         then select \"Sonar Room Correction\" as your output (or: pactl set-default-sink {SINK_NAME})."
    );
    Ok(())
}

fn status(store: &Store) -> Result<()> {
    let state = store.state()?;
    println!("Selected profile : {}", state.profile);
    let path = shm::default_path();
    match Shm::open_read_only(&path) {
        Ok(s) => {
            let (mut l, mut r) = (vec![0.0; MAX_TAPS], vec![0.0; MAX_TAPS]);
            match s.read_filter(&mut l, &mut r) {
                Some(f) => println!(
                    "Loaded filter    : {} ({} taps, {} Hz, generation {})",
                    f.name(),
                    f.taps,
                    f.sample_rate,
                    f.generation
                ),
                None => println!("Loaded filter    : none (plugin passes audio through)"),
            }
            let m = s.mix();
            println!(
                "Mix              : wet {:.0}% dry {:.0}% bypass {}",
                m.wet * 100.0,
                m.dry * 100.0,
                if m.bypass { "on" } else { "off" }
            );
            println!("Shared memory    : {}", path.display());
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            println!("Loaded filter    : none (run `sonar-room profile set <name>` or the daemon)")
        }
        Err(e) => println!("Shared memory    : {} unusable: {e}", path.display()),
    }
    println!(
        "Daemon           : {}",
        if watcher::daemon_running() {
            "running"
        } else {
            "not running"
        }
    );
    match Graph::query() {
        Ok(graph) => {
            println!("Default sink     : {}", graph.default_sink);
            println!(
                "Filter-chain     : {}",
                if graph.sink(SINK_NAME).is_some() {
                    "running"
                } else {
                    "not running"
                }
            );
            if let Some(d) = graph.corrected_device() {
                let config = watcher::Config::load()?;
                println!("Output device    : {}", d.description);
                println!("Matching profile : {}", config.profile_for(&d.identity()));
            }
        }
        Err(e) => println!("Audio server     : unavailable ({e:#})"),
    }
    let plugin = pipewire::default_plugin_path()?;
    let present = |p: &PathBuf| if p.is_file() { "installed" } else { "missing" };
    println!(
        "Plugin           : {} ({})",
        present(&plugin),
        plugin.display()
    );
    let conf = pipewire::config_path()?;
    println!("PipeWire config  : {} ({})", present(&conf), conf.display());
    Ok(())
}
