//! Acoustic measurement: Farina exponential sine sweep, inverse-filter
//! deconvolution, fractional-octave smoothing and correction-curve synthesis.

use std::f64::consts::PI;

use anyhow::{bail, ensure, Context, Result};
use rustfft::{num_complex::Complex64, FftPlanner};

use crate::fir::{self, bin_hz, DESIGN_FFT, MAX_BOOST_DB, SAMPLE_RATE};

/// Deepest cut a measured correction may apply.
const MAX_CUT_DB: f64 = 24.0;
/// Samples kept before the direct sound.
const PRE_WINDOW: usize = SAMPLE_RATE as usize / 100;
/// Samples kept after it: the direct sound plus early room decay.
const POST_WINDOW: usize = SAMPLE_RATE as usize / 2;
/// Level below the passband at which the speaker is considered rolled off.
const ROLLOFF_DB: f64 = 10.0;

#[derive(Clone, Copy, Debug)]
pub struct Sweep {
    pub f_start: f64,
    pub f_end: f64,
    pub seconds: f64,
}

impl Default for Sweep {
    fn default() -> Self {
        Self {
            f_start: 20.0,
            f_end: 20_000.0,
            seconds: 6.0,
        }
    }
}

impl Sweep {
    pub fn len(&self) -> usize {
        (self.seconds * SAMPLE_RATE as f64).round() as usize
    }

    /// Unit-amplitude exponential sweep with short edge fades.
    pub fn signal(&self) -> Vec<f64> {
        let sr = SAMPLE_RATE as f64;
        let n = self.len();
        let rate = (self.f_end / self.f_start).ln();
        let k = 2.0 * PI * self.f_start * self.seconds / rate;
        let (fade_in, fade_out) = (n / 100, SAMPLE_RATE as usize / 200);
        (0..n)
            .map(|i| {
                let t = i as f64 / sr;
                let mut v = (k * ((t / self.seconds * rate).exp() - 1.0)).sin();
                let ramp = |x: f64| 0.5 - 0.5 * (PI * x).cos();
                if i < fade_in {
                    v *= ramp(i as f64 / fade_in as f64);
                }
                if n - 1 - i < fade_out {
                    v *= ramp((n - 1 - i) as f64 / fade_out as f64);
                }
                v
            })
            .collect()
    }

    /// Farina's inverse filter: the time-reversed sweep with a 6 dB/octave
    /// envelope that cancels the sweep's pink spectrum.
    pub fn inverse(&self) -> Vec<f64> {
        let rate = (self.f_end / self.f_start).ln();
        let mut x = self.signal();
        x.reverse();
        let n = x.len();
        for (i, v) in x.iter_mut().enumerate() {
            *v *= (-(i as f64) / n as f64 * rate).exp();
        }
        x
    }
}

/// Linear convolution by FFT.
pub fn convolve(a: &[f64], b: &[f64]) -> Vec<f64> {
    let out_len = a.len() + b.len() - 1;
    let n = out_len.next_power_of_two();
    let mut planner = FftPlanner::new();
    let forward = planner.plan_fft_forward(n);
    let mut fa = vec![Complex64::default(); n];
    let mut fb = fa.clone();
    fa.iter_mut().zip(a).for_each(|(d, &s)| d.re = s);
    fb.iter_mut().zip(b).for_each(|(d, &s)| d.re = s);
    forward.process(&mut fa);
    forward.process(&mut fb);
    fa.iter_mut().zip(&fb).for_each(|(x, y)| *x *= y);
    planner.plan_fft_inverse(n).process(&mut fa);
    fa.truncate(out_len);
    fa.iter().map(|v| v.re / n as f64).collect()
}

/// Cut a tapered window around `centre`.
fn window(ir: &[f64], centre: usize) -> Vec<f64> {
    let fade_out = POST_WINDOW / 4;
    (0..PRE_WINDOW + POST_WINDOW)
        .map(|i| {
            let v = (centre + i)
                .checked_sub(PRE_WINDOW)
                .and_then(|j| ir.get(j))
                .copied()
                .unwrap_or(0.0);
            let tail = PRE_WINDOW + POST_WINDOW - i;
            let w = if i < PRE_WINDOW / 2 {
                0.5 - 0.5 * (PI * i as f64 / (PRE_WINDOW / 2) as f64).cos()
            } else if tail < fade_out {
                0.5 - 0.5 * (PI * tail as f64 / fade_out as f64).cos()
            } else {
                1.0
            };
            v * w
        })
        .collect()
}

/// Magnitude response (linear, bins `0..=DESIGN_FFT/2`) of the system that
/// turned the sweep into `recording`. Delay and level do not matter for shape.
pub fn transfer_magnitude(recording: &[f32], sweep: &Sweep) -> Result<Vec<f64>> {
    ensure!(
        recording.len() >= sweep.len(),
        "recording is shorter than the sweep"
    );
    ensure!(
        recording.iter().all(|v| v.is_finite()),
        "recording contains non-finite samples"
    );
    let inverse = sweep.inverse();
    let recorded: Vec<f64> = recording.iter().map(|&v| v as f64).collect();
    let response = convolve(&recorded, &inverse);
    let peak = response
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
        .map(|(i, _)| i)
        .context("empty response")?;
    ensure!(response[peak].abs() > 1e-9, "recording is silent");

    // The sweep deconvolved with itself, windowed identically, removes the
    // inverse filter's own gain and band-edge ripple.
    let reference = convolve(&sweep.signal(), &inverse);
    let measured = fir::spectrum(&window(&response, peak), DESIGN_FFT);
    let ideal = fir::spectrum(&window(&reference, sweep.len() - 1), DESIGN_FFT);
    let floor = ideal.iter().map(|c| c.norm()).fold(0.0, f64::max) * 1e-3;
    let mut magnitude: Vec<f64> = measured
        .iter()
        .zip(&ideal)
        .map(|(m, i)| m.norm() / i.norm().max(floor))
        .collect();
    // There is no signal outside the swept band. Hold the edge values so that
    // smoothing does not read silence as a roll-off and boost against it.
    let bin = |f: f64| (f / SAMPLE_RATE as f64 * DESIGN_FFT as f64).round() as usize;
    let low = bin(sweep.f_start).min(magnitude.len() - 1);
    let high = bin(sweep.f_end).min(magnitude.len() - 1);
    let (first, last) = (magnitude[low], magnitude[high]);
    magnitude[..low].fill(first);
    magnitude[high..].fill(last);
    Ok(magnitude)
}

/// Average power over a `1/fraction` octave window centred on every bin.
pub fn smooth(magnitude: &[f64], fraction: f64) -> Vec<f64> {
    let mut sum = Vec::with_capacity(magnitude.len() + 1);
    sum.push(0.0);
    for m in magnitude {
        sum.push(sum[sum.len() - 1] + m * m);
    }
    let half = 2f64.powf(0.5 / fraction);
    let last = magnitude.len() - 1;
    (0..magnitude.len())
        .map(|k| {
            let lo = ((k as f64 / half).floor() as usize).min(k);
            let hi = ((k as f64 * half).ceil() as usize).clamp(k, last);
            ((sum[hi + 1] - sum[lo]) / (hi + 1 - lo) as f64).sqrt()
        })
        .collect()
}

/// A piecewise curve of `(Hz, dB)` points, interpolated on log frequency.
#[derive(Clone, Debug, Default)]
pub struct Curve(Vec<(f64, f64)>);

impl Curve {
    /// Parse `frequency level` lines (whitespace, comma or semicolon
    /// separated), as found in microphone calibration files. Other lines are
    /// skipped.
    pub fn parse(text: &str) -> Result<Self> {
        let mut points: Vec<(f64, f64)> = text
            .lines()
            .filter_map(|line| {
                let mut t = line
                    .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
                    .filter(|t| !t.is_empty());
                let f: f64 = t.next()?.parse().ok()?;
                let db: f64 = t.next()?.parse().ok()?;
                (f > 0.0 && f.is_finite() && db.is_finite()).then_some((f, db))
            })
            .collect();
        if points.is_empty() {
            bail!("no `frequency dB` pairs found");
        }
        points.sort_by(|a, b| a.0.total_cmp(&b.0));
        Ok(Self(points))
    }

    pub fn at(&self, f: f64) -> f64 {
        let p = &self.0;
        match p.partition_point(|&(x, _)| x <= f) {
            _ if p.is_empty() => 0.0,
            0 => p[0].1,
            i if i == p.len() => p[i - 1].1,
            i => {
                let ((f0, a), (f1, b)) = (p[i - 1], p[i]);
                a + (b - a) * (f / f0).ln() / (f1 / f0).ln()
            }
        }
    }
}

#[derive(Clone, Debug)]
pub enum Target {
    Flat,
    /// Gentle in-room tilt: +4 dB bass shelf, -0.8 dB/octave above 1 kHz.
    House,
    Custom(Curve),
}

impl Target {
    pub fn at(&self, f: f64) -> f64 {
        match self {
            Self::Flat => 0.0,
            Self::House => 4.0 / (1.0 + (f / 105.0).powi(2)) - 0.8 * (f / 1000.0).log2().max(0.0),
            Self::Custom(c) => c.at(f),
        }
    }
}

#[derive(Clone, Debug)]
pub struct CorrectionOptions {
    pub target: Target,
    pub mic_calibration: Option<Curve>,
    /// Correction is only applied between these frequencies.
    pub f_min: f64,
    pub f_max: f64,
    pub smoothing_fraction: f64,
    pub taps: usize,
}

impl Default for CorrectionOptions {
    fn default() -> Self {
        Self {
            target: Target::Flat,
            mic_calibration: None,
            f_min: 20.0,
            f_max: 20_000.0,
            smoothing_fraction: 6.0,
            taps: sonar_room_ladspa::MAX_TAPS,
        }
    }
}

pub struct Correction {
    pub left: Vec<f32>,
    pub right: Vec<f32>,
    /// Headroom applied to both channels so the filters never exceed 0 dB.
    pub preamp_db: f64,
    /// Lowest frequency corrected per channel, after roll-off detection.
    pub low_limit_hz: [f64; 2],
}

/// Log-frequency weighted mean of `value` over `lo..hi` Hz.
fn band_mean(lo: f64, hi: f64, value: impl Fn(usize) -> f64) -> f64 {
    let (mut total, mut weight) = (0.0, 0.0);
    for k in 1..=DESIGN_FFT / 2 {
        if (lo..hi).contains(&bin_hz(k, DESIGN_FFT)) {
            total += value(k) / k as f64;
            weight += 1.0 / k as f64;
        }
    }
    total / weight
}

/// Design stereo correction filters from two measured magnitude responses.
pub fn correction(magnitudes: [&[f64]; 2], options: &CorrectionOptions) -> Result<Correction> {
    ensure!(
        options.f_min > 0.0 && options.f_min < options.f_max,
        "f-min must be positive and below f-max"
    );
    let measured = magnitudes.map(|m| {
        smooth(m, options.smoothing_fraction)
            .iter()
            .enumerate()
            .map(|(k, &v)| {
                let cal = options
                    .mic_calibration
                    .as_ref()
                    .map_or(0.0, |c| c.at(bin_hz(k, DESIGN_FFT)));
                fir::gain_to_db(v) - cal
            })
            .collect::<Vec<f64>>()
    });
    // One common level offset preserves the balance between the channels.
    let error = |ch: usize, k: usize| measured[ch][k] - options.target.at(bin_hz(k, DESIGN_FFT));
    let offset = band_mean(200.0, 4000.0, |k| (error(0, k) + error(1, k)) / 2.0);

    let mut low_limit_hz = [options.f_min; 2];
    let channels = [0, 1].map(|ch| {
        // Never push a speaker below where it stops producing sound.
        let passband = band_mean(200.0, 4000.0, |k| error(ch, k));
        let mut low = options.f_min;
        for k in (1..=DESIGN_FFT / 2).rev() {
            let f = bin_hz(k, DESIGN_FFT);
            if f < 500.0
                && error(ch, k) < passband - ROLLOFF_DB
                && sustained_rolloff(k, passband, &|k| error(ch, k))
            {
                low = low.max(f);
                break;
            }
        }
        low_limit_hz[ch] = low;
        let raw = |f: f64| {
            let k = ((f / SAMPLE_RATE as f64 * DESIGN_FFT as f64).round() as usize)
                .clamp(1, DESIGN_FFT / 2);
            (offset - error(ch, k)).clamp(-MAX_CUT_DB, MAX_BOOST_DB)
        };
        let high = options.f_max;
        fir::design(
            |f| {
                // Fade to unity over half an octave outside the corrected band.
                let edge = f.clamp(low, high);
                let outside = (f.max(1.0) / edge).log2().abs();
                raw(edge) * (1.0 - outside / 0.5).max(0.0)
            },
            options.taps,
        )
    });
    let [mut left, mut right] = channels;
    let preamp_db = -fir::peak_db(&left).max(fir::peak_db(&right)).max(0.0);
    let gain = fir::db_to_gain(preamp_db) as f32;
    left.iter_mut().chain(&mut right).for_each(|v| *v *= gain);
    Ok(Correction {
        left,
        right,
        preamp_db,
        low_limit_hz,
    })
}

/// True if the response stays rolled off for the whole octave below bin `k`,
/// which distinguishes a speaker's low limit from a narrow room null.
fn sustained_rolloff(k: usize, passband: f64, error: &dyn Fn(usize) -> f64) -> bool {
    let from = (k / 2).max(((15.0 / SAMPLE_RATE as f64) * DESIGN_FFT as f64) as usize);
    let count = k.saturating_sub(from) + 1;
    let below = (from.min(k)..=k)
        .filter(|&j| error(j) < passband - ROLLOFF_DB)
        .count();
    below * 10 >= count * 9
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::autoeq::{Filter, FilterKind};

    fn sweep() -> Sweep {
        Sweep {
            seconds: 3.0,
            ..Sweep::default()
        }
    }

    /// Play the sweep through `filters`, with delay, attenuation and silence.
    fn record(filters: &[Filter]) -> Vec<f32> {
        let mut x = vec![0.0f32; 3_333];
        x.extend(sweep().signal().iter().map(|&v| 0.25 * v as f32));
        x.extend(vec![0.0; 48_000]);
        filters
            .iter()
            .fold(x, |x, f| f.biquad(48_000.0).process(&x))
    }

    fn peak(fc: f64, gain_db: f64, q: f64) -> Filter {
        Filter {
            kind: FilterKind::Peak,
            fc,
            gain_db,
            q,
        }
    }

    fn response(filters: &[Filter], f: f64) -> f64 {
        filters
            .iter()
            .map(|x| x.biquad(48_000.0).magnitude_db(f, 48_000.0))
            .sum()
    }

    fn band() -> impl Iterator<Item = (usize, f64)> {
        (0..=DESIGN_FFT / 2)
            .map(|k| (k, bin_hz(k, DESIGN_FFT)))
            .filter(|(_, f)| (40.0..16_000.0).contains(f))
    }

    #[test]
    fn sweep_covers_requested_band() {
        let x = sweep().signal();
        assert_eq!(x.len(), 144_000);
        assert!(x.iter().all(|v| v.abs() <= 1.0));
        let crossings = |s: &[f64]| s.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
        // Instantaneous frequency in the last 10 ms is close to 20 kHz.
        let top = crossings(&x[x.len() - 720..x.len() - 240]) as f64 * 100.0;
        assert!((18_000.0..=20_000.0).contains(&top), "{top}");
    }

    #[test]
    fn perfect_system_needs_no_correction_anywhere_in_band() {
        let magnitude = transfer_magnitude(&record(&[]), &sweep()).unwrap();
        let c = correction([&magnitude, &magnitude], &CorrectionOptions::default()).unwrap();
        let applied = fir::magnitude_db(&c.left);
        for (k, &gain_db) in applied.iter().enumerate() {
            let f = bin_hz(k, DESIGN_FFT);
            let db = gain_db - c.preamp_db;
            if (20.0..=20_000.0).contains(&f) {
                assert!(db.abs() < 0.5, "{f:.0} Hz: {db:.2} dB");
            }
        }
    }

    #[test]
    fn deconvolution_recovers_a_known_system() {
        let filters = [peak(120.0, 6.0, 1.5), peak(2500.0, -7.0, 2.0)];
        let got = transfer_magnitude(&record(&filters), &sweep()).unwrap();
        // Level is arbitrary: compare shape relative to 700 Hz.
        let ref_bin = (700.0 / 48_000.0 * DESIGN_FFT as f64) as usize;
        let level = fir::gain_to_db(got[ref_bin]) - response(&filters, bin_hz(ref_bin, DESIGN_FFT));
        assert!((level - fir::gain_to_db(0.25)).abs() < 0.2, "{level}");
        for (k, f) in band() {
            let err = fir::gain_to_db(got[k]) - level - response(&filters, f);
            assert!(err.abs() < 0.3, "{f:.0} Hz off by {err:.2} dB");
        }
    }

    #[test]
    fn correction_flattens_the_system_without_exceeding_the_cap() {
        let filters = [peak(150.0, 8.0, 1.0), peak(3000.0, -4.0, 1.0)];
        let magnitude = transfer_magnitude(&record(&filters), &sweep()).unwrap();
        let c = correction([&magnitude, &magnitude], &CorrectionOptions::default()).unwrap();
        assert!(fir::peak_db(&c.left) <= 1e-3, "headroom preamp applied");
        let applied = fir::magnitude_db(&c.left);
        assert!(applied
            .iter()
            .all(|&v| v - c.preamp_db <= MAX_BOOST_DB + 1e-3));
        let total: Vec<f64> = band()
            .map(|(k, f)| applied[k] + response(&filters, f))
            .collect();
        let mean = total.iter().sum::<f64>() / total.len() as f64;
        assert!(total.iter().all(|v| (v - mean).abs() < 1.0));
    }

    #[test]
    fn does_not_boost_below_the_speakers_rolloff() {
        let hp = |fc| Filter {
            kind: FilterKind::HighPass,
            fc,
            gain_db: 0.0,
            q: 0.707,
        };
        let filters = [hp(80.0), hp(80.0)];
        let magnitude = transfer_magnitude(&record(&filters), &sweep()).unwrap();
        let c = correction([&magnitude, &magnitude], &CorrectionOptions::default()).unwrap();
        assert!(
            (45.0..80.0).contains(&c.low_limit_hz[0]),
            "{:?}",
            c.low_limit_hz
        );
        let applied = fir::magnitude_db(&c.left);
        let k25 = (25.0 / 48_000.0 * DESIGN_FFT as f64) as usize;
        assert!(applied[k25] - c.preamp_db < 0.5);
    }

    #[test]
    fn smoothing_preserves_flat_and_reduces_narrow_peaks() {
        let mut m = vec![1.0; 4097];
        assert!(smooth(&m, 6.0).iter().all(|v| (v - 1.0).abs() < 1e-12));
        m[1000] = 10.0;
        let s = smooth(&m, 6.0);
        assert!(s[1000] < 2.0 && s[1000] > 1.0 && (s[2000] - 1.0).abs() < 1e-12);
    }

    #[test]
    fn curves_interpolate_on_log_frequency() {
        let c = Curve::parse("\"Sens\"\n100 0\n10000, 10\n").unwrap();
        assert!((c.at(1000.0) - 5.0).abs() < 1e-9);
        assert_eq!((c.at(10.0), c.at(20_000.0)), (0.0, 10.0));
        assert!(Curve::parse("nothing here").is_err());
    }
}
