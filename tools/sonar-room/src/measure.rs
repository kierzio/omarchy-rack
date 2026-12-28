//! Live measurement: play a sweep and record it with `pw-cat`.

use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, ensure, Context, Result};

use crate::fir::{self, SAMPLE_RATE};
use crate::pipewire::{pactl, Graph, SINK_NAME};
use crate::sweep::Sweep;
use crate::wav;

/// Private scratch directory, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Self> {
        let base =
            std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let dir = base.join(format!("sonar-room-measure-{}-{stamp}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Stops the recorder even if playback fails.
struct Recorder(Child);

impl Recorder {
    /// SIGINT lets pw-cat finalise the WAV header.
    fn stop(&mut self) -> Result<()> {
        if self.0.try_wait()?.is_none() {
            // SAFETY: signalling a child we own and have not yet reaped.
            unsafe { libc::kill(self.0.id() as libc::pid_t, libc::SIGINT) };
            self.0.wait()?;
        }
        Ok(())
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[derive(Debug)]
pub struct Devices {
    pub output: String,
    pub input: String,
}

/// Use the given devices, or the hardware behind the default sink and the
/// default source. Measuring through a correction filter would be meaningless.
pub fn resolve_devices(output: Option<String>, input: Option<String>) -> Result<Devices> {
    let graph = Graph::query()?;
    let output = match output {
        Some(o) => o,
        None => graph
            .hardware_behind(&graph.default_sink)
            .context("cannot find a hardware output; pass --output <sink>")?
            .name
            .clone(),
    };
    ensure!(
        !output.starts_with(SINK_NAME),
        "measure the hardware sink, not the correction sink"
    );
    // pw-cat silently falls back to the default device for unknown targets.
    let sink = graph
        .sink(&output)
        .with_context(|| format!("no sink named {output:?} (see `pactl list short sinks`)"))?;
    if !sink.is_hardware() {
        println!("Warning: {output} is a virtual sink; its processing will be measured too.");
    }
    let input = match input {
        Some(i) => i,
        None => pactl(&["get-default-source"])?.trim().to_string(),
    };
    ensure!(
        !input.ends_with(".monitor"),
        "the input {input} is a monitor, not a microphone; pass --input <source>"
    );
    ensure!(
        pactl(&["list", "short", "sources"])?
            .lines()
            .any(|l| l.split('\t').nth(1) == Some(input.as_str())),
        "no source named {input:?} (see `pactl list short sources`)"
    );
    Ok(Devices { output, input })
}

fn record_one(devices: &Devices, playback: &Path, capture: &Path) -> Result<Vec<f32>> {
    let rate = SAMPLE_RATE.to_string();
    let mut recorder = Recorder(
        Command::new("pw-cat")
            .args([
                "--record",
                "--rate",
                &rate,
                "--channels",
                "1",
                "--format",
                "f32",
            ])
            .args(["--target", &devices.input])
            .arg(capture)
            .stdin(Stdio::null())
            .spawn()
            .context("starting pw-cat (is pipewire installed?)")?,
    );
    sleep(Duration::from_millis(500));
    if let Some(status) = recorder.0.try_wait()? {
        bail!("recording stopped immediately ({status})");
    }
    let status = Command::new("pw-cat")
        .args(["--playback", "--target", &devices.output])
        .arg(playback)
        .stdin(Stdio::null())
        .status()
        .context("starting pw-cat")?;
    ensure!(status.success(), "playback failed ({status})");
    sleep(Duration::from_millis(500));
    recorder.stop()?;
    let mut wav = wav::read(capture)?;
    ensure!(!wav.channels.is_empty(), "empty recording");
    Ok(wav.channels.swap_remove(0))
}

/// Check that a recording is usable.
pub fn check_level(samples: &[f32]) -> Result<()> {
    let peak = samples.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    let db = fir::gain_to_db(peak as f64);
    println!("  recorded peak {db:.1} dBFS");
    ensure!(
        db > -50.0,
        "the microphone signal is too quiet; check the input, its gain and the output volume"
    );
    ensure!(
        db < -0.1,
        "the recording clipped; lower the microphone gain or output volume"
    );
    Ok(())
}

/// Sweep the left then the right speaker and return both recordings.
pub fn capture(devices: &Devices, sweep: &Sweep, level_db: f64) -> Result<[Vec<f32>; 2]> {
    let scratch = Scratch::new()?;
    let gain = fir::db_to_gain(level_db.min(-3.0));
    let lead = vec![0.0f32; SAMPLE_RATE as usize / 2];
    let mut signal = lead.clone();
    signal.extend(sweep.signal().iter().map(|&v| (v * gain) as f32));
    signal.extend(vec![0.0f32; SAMPLE_RATE as usize]);
    let silence = vec![0.0f32; signal.len()];

    let mut out = [Vec::new(), Vec::new()];
    for (ch, name) in ["left", "right"].into_iter().enumerate() {
        let playback = scratch.0.join(format!("{name}.wav"));
        let channels: [&[f32]; 2] = if ch == 0 {
            [&signal, &silence]
        } else {
            [&silence, &signal]
        };
        wav::write(&playback, SAMPLE_RATE, &channels)?;
        println!("Sweeping {name} channel ...");
        out[ch] = record_one(
            devices,
            &playback,
            &scratch.0.join(format!("{name}-mic.wav")),
        )?;
        check_level(&out[ch])?;
    }
    Ok(out)
}
