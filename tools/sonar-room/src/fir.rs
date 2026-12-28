//! Offline FIR design: minimum-phase reconstruction with a boost ceiling.

use rustfft::{num_complex::Complex64, FftPlanner};

pub const SAMPLE_RATE: u32 = 48_000;
/// Grid used for design and analysis (0.73 Hz spacing at 48 kHz).
pub const DESIGN_FFT: usize = 65_536;
/// Grid used to verify the boost ceiling.
const VERIFY_FFT: usize = 4 * DESIGN_FFT;
/// No correction filter may amplify any frequency by more than this.
pub const MAX_BOOST_DB: f64 = 6.0;

pub fn db_to_gain(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

pub fn gain_to_db(gain: f64) -> f64 {
    20.0 * gain.max(1e-9).log10()
}

/// Frequency of bin `k` in an `n`-point transform.
pub fn bin_hz(k: usize, n: usize) -> f64 {
    k as f64 * SAMPLE_RATE as f64 / n as f64
}

fn transform(data: &mut [Complex64], inverse: bool) {
    let mut planner = FftPlanner::new();
    let fft = if inverse {
        planner.plan_fft_inverse(data.len())
    } else {
        planner.plan_fft_forward(data.len())
    };
    fft.process(data);
    if inverse {
        let scale = 1.0 / data.len() as f64;
        data.iter_mut().for_each(|v| *v *= scale);
    }
}

/// Zero-padded spectrum of `signal`, bins `0..=n/2`. `n` must cover the signal.
pub fn spectrum(signal: &[f64], n: usize) -> Vec<Complex64> {
    assert!(signal.len() <= n);
    let mut data = vec![Complex64::default(); n];
    for (d, &s) in data.iter_mut().zip(signal) {
        d.re = s;
    }
    transform(&mut data, false);
    data.truncate(n / 2 + 1);
    data
}

/// Minimum-phase impulse response with the given linear magnitudes, via the
/// folded real cepstrum (equivalent to the Hilbert transform of the log
/// magnitude). `magnitude` holds bins `0..=n/2`.
pub fn minimum_phase(magnitude: &[f64], taps: usize) -> Vec<f64> {
    let half = magnitude.len() - 1;
    let n = 2 * half;
    let mut data: Vec<Complex64> = (0..n)
        .map(|k| {
            let m = magnitude[if k <= half { k } else { n - k }];
            Complex64::new(m.max(1e-6).ln(), 0.0)
        })
        .collect();
    transform(&mut data, true);
    for (i, v) in data.iter_mut().enumerate() {
        let weight = match i {
            0 => 1.0,
            i if i < half => 2.0,
            i if i == half => 1.0,
            _ => 0.0,
        };
        *v = Complex64::new(v.re * weight, 0.0);
    }
    transform(&mut data, false);
    data.iter_mut().for_each(|v| *v = v.exp());
    transform(&mut data, true);

    let taps = taps.clamp(1, n);
    let mut h: Vec<f64> = data[..taps].iter().map(|v| v.re).collect();
    // Half-Hann fade over the final eighth so truncation does not ripple.
    let fade = taps / 8;
    for i in 0..fade {
        let x = (i + 1) as f64 / fade as f64;
        h[taps - fade + i] *= 0.5 * (1.0 + (std::f64::consts::PI * x).cos());
    }
    h
}

fn peak_db_on(taps: &[f32], n: usize) -> f64 {
    let signal: Vec<f64> = taps.iter().map(|&v| v as f64).collect();
    let peak = spectrum(&signal, n)
        .iter()
        .map(|c| c.norm())
        .fold(0.0, f64::max);
    gain_to_db(peak)
}

/// Highest gain of a filter at any frequency, in dB.
pub fn peak_db(taps: &[f32]) -> f64 {
    peak_db_on(taps, VERIFY_FFT.max(taps.len().next_power_of_two()))
}

/// Magnitude in dB on the design grid (bins `0..=DESIGN_FFT/2`).
pub fn magnitude_db(taps: &[f32]) -> Vec<f64> {
    let signal: Vec<f64> = taps.iter().map(|&v| v as f64).collect();
    spectrum(&signal, DESIGN_FFT)
        .iter()
        .map(|c| gain_to_db(c.norm()))
        .collect()
}

/// Turn a desired gain curve (dB against Hz) into minimum-phase taps whose
/// response never exceeds [`MAX_BOOST_DB`].
pub fn design(curve_db: impl Fn(f64) -> f64, taps: usize) -> Vec<f32> {
    let magnitude: Vec<f64> = (0..=DESIGN_FFT / 2)
        .map(|k| db_to_gain(curve_db(bin_hz(k, DESIGN_FFT)).min(MAX_BOOST_DB)))
        .collect();
    let mut h: Vec<f32> = minimum_phase(&magnitude, taps)
        .iter()
        .map(|&v| v as f32)
        .collect();
    // Truncation can overshoot the clamp slightly; make the ceiling exact.
    let peak = peak_db(&h);
    if peak > MAX_BOOST_DB {
        let trim = db_to_gain(MAX_BOOST_DB - peak - 1e-4) as f32;
        h.iter_mut().for_each(|v| *v *= trim);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boost_is_capped_at_six_db() {
        for taps in [256, 4096, 16_384] {
            // +20 dB bell at 60 Hz, +15 dB shelf at the top, a narrow -18 dB notch.
            let curve = |f: f64| {
                let bell = 20.0 * (-((f.max(1.0) / 60.0).log2()).powi(2) * 4.0).exp();
                let shelf = if f > 8000.0 { 15.0 } else { 0.0 };
                let notch = if (900.0..1100.0).contains(&f) {
                    -18.0
                } else {
                    0.0
                };
                bell + shelf + notch
            };
            let h = design(curve, taps);
            assert_eq!(h.len(), taps);
            assert!(peak_db(&h) <= MAX_BOOST_DB + 1e-3, "{}", peak_db(&h));
            assert!(peak_db(&h) > 4.0, "the boost must still be applied");
        }
    }

    #[test]
    fn follows_requested_curve_and_is_minimum_phase() {
        let curve = |f: f64| -8.0 * (-((f.max(1.0) / 1000.0).log2()).powi(2)).exp();
        let h = design(curve, 16_384);
        let got = magnitude_db(&h);
        for (k, &db) in got.iter().enumerate().skip(30) {
            assert!((db - curve(bin_hz(k, DESIGN_FFT))).abs() < 0.1);
        }
        // Minimum phase concentrates energy at the very start.
        let energy = |s: &[f32]| s.iter().map(|&v| (v as f64).powi(2)).sum::<f64>();
        assert!(energy(&h[..256]) / energy(&h) > 0.999);
    }

    #[test]
    fn flat_curve_is_a_unit_impulse() {
        let h = design(|_| 0.0, 1024);
        assert!((h[0] - 1.0).abs() < 1e-6);
        assert!(h[1..].iter().all(|v| v.abs() < 1e-6));
    }
}
