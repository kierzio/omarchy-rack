//! Offline band-limited resampling (Blackman-windowed sinc).

const ZEROS: usize = 32;
const STEPS: usize = 512;

/// Resample one channel from `from` Hz to `to` Hz.
pub fn resample(input: &[f32], from: u32, to: u32) -> Vec<f32> {
    if from == to || from == 0 || to == 0 {
        return input.to_vec();
    }
    let ratio = to as f64 / from as f64;
    let cutoff = ratio.min(1.0) * 0.95;
    // Kernel over [0, ZEROS] zero crossings, linearly interpolated.
    let table: Vec<f32> = (0..=ZEROS * STEPS + 1)
        .map(|i| {
            let x = (i as f64 / STEPS as f64).min(ZEROS as f64);
            let px = std::f64::consts::PI * x;
            let sinc = if x == 0.0 { 1.0 } else { px.sin() / px };
            let w = px / ZEROS as f64;
            (sinc * (0.42 + 0.5 * w.cos() + 0.08 * (2.0 * w).cos())) as f32
        })
        .collect();
    let half = ZEROS as f64 / cutoff;
    let len = (input.len() as f64 * ratio).round() as usize;
    (0..len)
        .map(|n| {
            let centre = n as f64 / ratio;
            let first = (centre - half).ceil().max(0.0) as usize;
            let last = ((centre + half).floor() as usize).min(input.len().saturating_sub(1));
            let mut acc = 0.0f32;
            for (i, &x) in input.iter().enumerate().take(last + 1).skip(first) {
                let at = (centre - i as f64).abs() * cutoff * STEPS as f64;
                let k = (at as usize).min(ZEROS * STEPS);
                let frac = (at - k as f64) as f32;
                acc += x * (table[k] + (table[k + 1] - table[k]) * frac);
            }
            acc * cutoff as f32
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::needless_range_loop)] // the index is also the time base
    fn sine_survives_rate_conversion() {
        let tone = |sr: u32, i: usize| {
            (std::f64::consts::TAU * 1000.0 * i as f64 / sr as f64).sin() as f32
        };
        let input: Vec<f32> = (0..48_000).map(|i| tone(48_000, i)).collect();
        let out = resample(&input, 48_000, 44_100);
        assert_eq!(out.len(), 44_100);
        for i in 100..44_000 {
            assert!((out[i] - tone(44_100, i)).abs() < 2e-3, "sample {i}");
        }
    }
}
