//! `stemwire split`: WAV in, four WAV stems out.

use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};
use stemwire_ladspa::separator::separate_offline;
use stemwire_ladspa::{STEMS, STEM_NAMES};

use crate::onnx::{self, ModelKind, Runtime, Session, Stereo};
use crate::resample::resample;

pub struct Options {
    pub input: PathBuf,
    pub out: Option<PathBuf>,
    pub model: Option<PathBuf>,
    pub n_fft: Option<usize>,
    pub dsp_only: bool,
}

/// `$STEMWIRE_MODELS`, else `$XDG_DATA_HOME/stemwire/models`.
pub fn models_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("STEMWIRE_MODELS") {
        return dir.into();
    }
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| crate::home().join(".local/share"))
        .join("stemwire/models")
}

/// Models chosen explicitly, else every `*.onnx` in the models directory.
pub fn configured_models(explicit: Option<&Path>) -> Vec<PathBuf> {
    if let Some(p) = explicit {
        return vec![p.to_owned()];
    }
    if let Some(p) = std::env::var_os("STEMWIRE_MODEL").filter(|p| !p.is_empty()) {
        return vec![p.into()];
    }
    let mut found: Vec<PathBuf> = std::fs::read_dir(models_dir())
        .into_iter()
        .flatten()
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| {
            p.extension()
                .is_some_and(|x| x.eq_ignore_ascii_case("onnx"))
        })
        .collect();
    found.sort();
    found
}

pub fn read_wav(path: &Path) -> Result<(u32, Stereo)> {
    let mut reader =
        hound::WavReader::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let spec = reader.spec();
    let channels = spec.channels as usize;
    ensure!(channels > 0 && spec.sample_rate > 0, "invalid WAV header");
    let samples: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => reader.samples::<f32>().collect::<Result<_, _>>()?,
        hound::SampleFormat::Int => {
            let scale = 1.0 / (1u64 << (spec.bits_per_sample - 1)) as f32;
            reader
                .samples::<i32>()
                .map(|s| s.map(|v| v as f32 * scale))
                .collect::<Result<_, _>>()?
        }
    };
    // Mono is duplicated; only the front pair of surround files is used.
    let right = usize::from(channels > 1);
    let audio = [
        samples.chunks_exact(channels).map(|f| f[0]).collect(),
        samples.chunks_exact(channels).map(|f| f[right]).collect(),
    ];
    Ok((spec.sample_rate, audio))
}

pub fn write_wav(path: &Path, sample_rate: u32, audio: &Stereo) -> Result<()> {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut w = hound::WavWriter::create(path, spec)
        .with_context(|| format!("cannot create {}", path.display()))?;
    for (l, r) in audio[0].iter().zip(&audio[1]) {
        w.write_sample(*l)?;
        w.write_sample(*r)?;
    }
    w.finalize()?;
    Ok(())
}

/// Neural separation at the model rate. Stems no model covers come from the DSP.
fn neural(models: &[PathBuf], audio: &Stereo, n_fft: Option<usize>) -> Result<[Stereo; STEMS]> {
    let rt = Runtime::load(&onnx::runtime_path())?;
    let mut spectral: [Option<Stereo>; STEMS] = Default::default();
    for path in models {
        let session = Session::open(&rt, path)?;
        match onnx::model_kind(&session.inputs, &session.outputs)? {
            ModelKind::Waveform => {
                println!("neural: {} (waveform, all stems)", path.display());
                return onnx::run_waveform(&session, audio);
            }
            ModelKind::Spectrogram => {
                let (stem, instrumental) = onnx::stem_from_name(path).with_context(|| {
                    format!(
                        "{}: put vocals, drums, bass, other or inst in the file name",
                        path.display()
                    )
                })?;
                if spectral[stem].is_some() {
                    println!("neural: skipping {} (stem already covered)", path.display());
                    continue;
                }
                let n_fft = n_fft.unwrap_or_else(|| onnx::default_mdx_fft(stem));
                println!(
                    "neural: {} ({}, n_fft {n_fft})",
                    path.display(),
                    STEM_NAMES[stem]
                );
                let mut out = onnx::run_spectrogram(&session, audio, n_fft)?;
                if instrumental {
                    for c in 0..2 {
                        for (o, x) in out[c].iter_mut().zip(&audio[c]) {
                            *o = x - *o;
                        }
                    }
                }
                spectral[stem] = Some(out);
            }
        }
    }
    if spectral.iter().all(Option::is_none) {
        bail!("no usable model found");
    }

    // Split what the models did not claim with the DSP separator.
    let mut residual = audio.clone();
    for stem in spectral.iter().flatten() {
        for c in 0..2 {
            residual[c]
                .iter_mut()
                .zip(&stem[c])
                .for_each(|(r, s)| *r -= s);
        }
    }
    let mut dsp = separate_offline(onnx::MODEL_RATE, &residual[0], &residual[1]);
    // DSP content for an already-predicted stem is moved to the first uncovered one.
    let spare = (0..STEMS).rev().find(|&s| spectral[s].is_none());
    if let Some(spare) = spare {
        for s in (0..STEMS).filter(|&s| spectral[s].is_some()) {
            let leftover = std::mem::take(&mut dsp[s]);
            for c in 0..2 {
                dsp[spare][c]
                    .iter_mut()
                    .zip(&leftover[c])
                    .for_each(|(d, v)| *d += v);
            }
        }
    }
    let mut spectral = spectral.into_iter();
    Ok(dsp.map(|d| spectral.next().flatten().unwrap_or(d)))
}

pub fn split(opts: &Options) -> Result<()> {
    let (rate, audio) = read_wav(&opts.input)?;
    let out = opts.out.clone().unwrap_or_else(|| {
        let name = opts.input.file_stem().unwrap_or_default().to_string_lossy();
        format!("{name}_stems").into()
    });
    std::fs::create_dir_all(&out).with_context(|| format!("cannot create {}", out.display()))?;

    let source = opts.input.canonicalize()?;
    let targets: [PathBuf; STEMS] =
        std::array::from_fn(|s| out.join(format!("{}.wav", STEM_NAMES[s])));
    for t in &targets {
        ensure!(
            t.canonicalize().map_or(true, |t| t != source),
            "refusing to overwrite the input file {}",
            t.display()
        );
    }

    let models = if opts.dsp_only {
        Vec::new()
    } else {
        configured_models(opts.model.as_deref())
    };
    let stems = if models.is_empty() {
        println!("engine: DSP (no ONNX model configured)");
        separate_offline(rate, &audio[0], &audio[1])
    } else {
        let at_model: Stereo = std::array::from_fn(|c| resample(&audio[c], rate, onnx::MODEL_RATE));
        let stems = neural(&models, &at_model, opts.n_fft)
            .context("neural separation failed (use --dsp for the DSP separator)")?;
        stems.map(|stem| {
            std::array::from_fn(|c| {
                let mut v = resample(&stem[c], onnx::MODEL_RATE, rate);
                v.resize(audio[c].len(), 0.0);
                v
            })
        })
    };

    for (stem, target) in stems.iter().zip(&targets) {
        write_wav(target, rate, stem)?;
        println!("wrote {}", target.display());
    }
    Ok(())
}
