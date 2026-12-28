//! Command line interface.

use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use stemwire_ladspa::shm::Shm;
use stemwire_ladspa::{STEMS, STEM_NAMES};

use crate::control::{engine_active, to_db, Preset, Stem};
use crate::onnx::{self, Runtime, Session};
use crate::{pipewire, split, tui};

#[derive(Parser)]
#[command(
    name = "stemwire",
    version,
    about = "Real-time 4-stem separator and mixer for PipeWire"
)]
pub struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show mixer state, meters and installation
    Status,
    /// Change one stem: a gain in dB (-60..12), mute, unmute, solo or unsolo
    Set {
        stem: Stem,
        #[arg(allow_hyphen_values = true)]
        value: String,
    },
    /// Apply a mix preset
    Preset { name: Preset },
    /// Pass audio through unseparated (latency is unchanged)
    Bypass { state: Switch },
    /// Split a WAV file into vocals, drums, bass and other
    Split {
        input: PathBuf,
        /// Output directory [default: <input>_stems]
        #[arg(long)]
        out: Option<PathBuf>,
        /// ONNX model to use instead of the models directory
        #[arg(long, conflicts_with = "dsp")]
        model: Option<PathBuf>,
        /// STFT size for MDX spectrogram models
        #[arg(long, value_parser = parse_fft)]
        n_fft: Option<usize>,
        /// Use the DSP separator even if models are installed
        #[arg(long)]
        dsp: bool,
    },
    /// Show ONNX Runtime and installed models
    Models,
    /// Interactive mixer
    Tui,
    /// Install the PipeWire filter-chain sink (a new drop-in config file)
    InstallPipewire {
        /// node.name of the sink to play into [default: follow the default sink]
        #[arg(long)]
        target: Option<String>,
        /// Replace a config file stemwire did not write
        #[arg(long)]
        force: bool,
        /// Print the config without writing it
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Switch {
    On,
    Off,
}

fn parse_fft(s: &str) -> Result<usize, String> {
    match s.parse::<usize>() {
        Ok(n) if (64..=65_536).contains(&n) && n % 2 == 0 => Ok(n),
        _ => Err("expected an even number between 64 and 65536".into()),
    }
}

#[derive(Debug, PartialEq)]
pub enum Change {
    Gain(f32),
    Mute(bool),
    Solo(bool),
}

pub fn parse_change(value: &str) -> Result<Change> {
    Ok(match value.to_ascii_lowercase().as_str() {
        "mute" => Change::Mute(true),
        "unmute" => Change::Mute(false),
        "solo" => Change::Solo(true),
        "unsolo" => Change::Solo(false),
        other => {
            let db: f32 = other
                .trim_end_matches("db")
                .parse()
                .context("expected a gain in dB, mute, unmute, solo or unsolo")?;
            if !(-60.0..=12.0).contains(&db) {
                bail!("gain must be between -60 (silent) and +12 dB");
            }
            Change::Gain(db)
        }
    })
}

fn open_shm() -> Result<Shm> {
    let path = stemwire_ladspa::shm::default_path();
    Shm::open(&path).with_context(|| format!("cannot open shared memory {}", path.display()))
}

fn describe_stem(shm: &Shm, s: usize, live: bool) -> String {
    let gain = shm.gain_db(s);
    let gain = if gain <= -60.0 {
        "  -inf".into()
    } else {
        format!("{gain:+6.1}")
    };
    let level = |v: f32| {
        if live && v > 1e-6 {
            format!("{:6.1}", to_db(v))
        } else {
            "     -".into()
        }
    };
    format!(
        "{:<7} {gain} dB  {}  {}  rms {} dBFS  peak {} dBFS",
        STEM_NAMES[s],
        if shm.muted(s) { "MUTE" } else { "    " },
        if shm.soloed(s) { "SOLO" } else { "    " },
        level(shm.rms(s)),
        level(shm.peak(s)),
    )
}

fn status() -> Result<()> {
    let shm = open_shm()?;
    let live = engine_active(&shm);
    println!("shared memory  {}", shm.path().display());
    if live {
        println!(
            "engine         running at {} Hz ({} callbacks)",
            shm.sample_rate(),
            shm.callbacks()
        );
    } else {
        println!("engine         idle (no audio flowing through the plugin)");
    }
    println!("bypass         {}", if shm.bypass() { "on" } else { "off" });
    for s in 0..STEMS {
        println!("{}", describe_stem(&shm, s, live));
    }
    let found = |p: PathBuf| {
        format!(
            "{}{}",
            p.display(),
            if p.is_file() { "" } else { "  (not installed)" }
        )
    };
    println!("plugin         {}", found(pipewire::plugin_path()));
    println!("pipewire conf  {}", found(pipewire::config_path()));
    Ok(())
}

fn models() -> Result<()> {
    let path = onnx::runtime_path();
    let runtime = Runtime::load(&path);
    match &runtime {
        Ok(rt) => println!("onnx runtime   {} ({})", rt.version, rt.path.display()),
        Err(e) => println!("onnx runtime   unavailable: {e:#}"),
    }
    println!("models dir     {}", split::models_dir().display());
    let found = split::configured_models(None);
    if found.is_empty() {
        println!("models         none; `split` uses the DSP separator");
        println!("               add a Demucs waveform export, or MDX-Net models named *vocals*.onnx etc.");
    }
    for model in found {
        println!("model          {}", model.display());
        let Ok(rt) = &runtime else { continue };
        match Session::open(rt, &model) {
            Ok(s) => {
                match onnx::model_kind(&s.inputs, &s.outputs) {
                    Ok(kind) => println!("               type   {kind:?}"),
                    Err(e) => println!("               unusable: {e}"),
                }
                for (label, list) in [("input", &s.inputs), ("output", &s.outputs)] {
                    for io in list {
                        println!(
                            "               {label:<6} {} {:?}",
                            io.name.to_string_lossy(),
                            io.shape
                        );
                    }
                }
            }
            Err(e) => println!("               failed to load: {e:#}"),
        }
    }
    Ok(())
}

pub fn run() -> Result<()> {
    match Cli::parse().command {
        Command::Status => status(),
        Command::Set { stem, value } => {
            let change = parse_change(&value)?;
            let shm = open_shm()?;
            let s = stem.index();
            match change {
                Change::Gain(db) => shm.set_gain_db(s, db),
                Change::Mute(on) => shm.set_muted(s, on),
                Change::Solo(on) => shm.set_soloed(s, on),
            }
            println!("{}", describe_stem(&shm, s, false));
            Ok(())
        }
        Command::Preset { name } => {
            name.apply(&open_shm()?);
            println!("preset {}", name.name());
            Ok(())
        }
        Command::Bypass { state } => {
            let on = matches!(state, Switch::On);
            open_shm()?.set_bypass(on);
            println!("bypass {}", if on { "on" } else { "off" });
            Ok(())
        }
        Command::Split {
            input,
            out,
            model,
            n_fft,
            dsp,
        } => split::split(&split::Options {
            input,
            out,
            model,
            n_fft,
            dsp_only: dsp,
        }),
        Command::Models => models(),
        Command::Tui => tui::run(&open_shm()?),
        Command::InstallPipewire {
            target,
            force,
            dry_run,
        } => pipewire::install(target.as_deref(), force, dry_run),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn parses_commands() {
        Cli::command().debug_assert();
        for args in [
            ["set", "bass", "-6"].as_slice(),
            &["set", "vocals", "mute"],
            &["preset", "drums-only"],
            &["preset", "bass-isolate"],
            &["split", "a.wav", "--out", "d"],
        ] {
            Cli::try_parse_from(std::iter::once("stemwire").chain(args.iter().copied())).unwrap();
        }
        assert_eq!(parse_change("-6dB").unwrap(), Change::Gain(-6.0));
        assert_eq!(parse_change("+3").unwrap(), Change::Gain(3.0));
        assert!(parse_change("20").is_err());
        assert!(parse_change("nan").is_err());
        assert!(parse_change("loud").is_err());
    }
}
