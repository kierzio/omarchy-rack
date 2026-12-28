//! Streaming 4-stem separator.
//!
//! Every analysis frame is split into four complementary spectra whose sum is the
//! input spectrum, so the four stems always add back to the (delayed) input:
//!
//! * **Drums** – Harmonic/Percussive Source Separation: a median across time
//!   estimates the harmonic part, a median across frequency the percussive part.
//!   Below the crossover, energy in excess of the time median also counts as
//!   percussive, because a kick drum is too narrow-band for the frequency median.
//! * **Bass** – the harmonic part weighted by a Linkwitz-Riley 4th-order low-pass
//!   magnitude response at [`CROSSOVER_HZ`]. It is applied zero-phase, so its
//!   complement (the LR4 high-pass magnitude) sums with it to exactly 1.
//! * **Vocals** – the phase-coherent centre (mid) of the remaining harmonic part,
//!   limited to the vocal band.
//! * **Other** – everything left (stereo width, out-of-band harmonics).
//!
//! All buffers are allocated in [`Separator::new`]; processing never allocates.

use std::sync::Arc;

use rustfft::{num_complex::Complex32, Fft, FftPlanner};

use crate::{BASS, DRUMS, OTHER, STEMS, VOCALS};

pub const CROSSOVER_HZ: f32 = 180.0;
/// Vocal band edges: fade-in between the first two, fade-out between the last two.
pub const VOCAL_BAND_HZ: [f32; 4] = [220.0, 350.0, 5000.0, 6000.0];
const TIME_MEDIAN: usize = 17;
const FREQ_MEDIAN: usize = 17;

/// One stereo sample per stem.
pub type StemFrame = [[f32; 2]; STEMS];

/// LR4 low-pass magnitude; the matching high-pass is `1 - lr4_lowpass`.
pub fn lr4_lowpass(freq: f32, cutoff: f32) -> f32 {
    let r = freq / cutoff;
    1.0 / (1.0 + r * r * r * r)
}

fn raised_cosine(x: f32, lo: f32, hi: f32) -> f32 {
    let t = ((x - lo) / (hi - lo)).clamp(0.0, 1.0);
    0.5 - 0.5 * (std::f32::consts::PI * t).cos()
}

fn median(values: &mut [f32]) -> f32 {
    let mid = values.len() / 2;
    *values.select_nth_unstable_by(mid, f32::total_cmp).1
}

pub fn fft_size_for(sample_rate: u32) -> usize {
    match sample_rate {
        0..=63_999 => 2048,
        64_000..=127_999 => 4096,
        _ => 8192,
    }
}

pub struct Separator {
    n: usize,
    hop: usize,
    bins: usize,
    forward: Arc<dyn Fft<f32>>,
    inverse: Arc<dyn Fft<f32>>,
    scratch: Vec<Complex32>,
    window: Vec<f32>,
    /// Per-bin LR4 low-pass weight.
    low: Vec<f32>,
    /// Per-bin vocal band weight.
    vocal_band: Vec<f32>,
    input: [Vec<f32>; 2],
    spectrum: Vec<Complex32>,
    stem_spectra: [Vec<Complex32>; STEMS],
    magnitude: Vec<f32>,
    /// `TIME_MEDIAN` frames of magnitudes, interleaved per bin.
    history: Vec<f32>,
    history_at: usize,
    overlap: [[Vec<f32>; 2]; STEMS],
    ready: [[Vec<f32>; 2]; STEMS],
    pos: usize,
}

impl Separator {
    pub fn new(sample_rate: u32) -> Self {
        let n = fft_size_for(sample_rate);
        let hop = n / 4;
        let bins = n / 2 + 1;
        let mut planner = FftPlanner::new();
        let forward = planner.plan_fft_forward(n);
        let inverse = planner.plan_fft_inverse(n);
        let scratch_len = forward
            .get_inplace_scratch_len()
            .max(inverse.get_inplace_scratch_len());
        // Periodic sqrt-Hann used for both analysis and synthesis.
        let window = (0..n)
            .map(|i| (std::f32::consts::PI * i as f32 / n as f32).sin())
            .collect();
        let hz = |k: usize| k as f32 * sample_rate.max(1) as f32 / n as f32;
        let low = (0..bins)
            .map(|k| lr4_lowpass(hz(k), CROSSOVER_HZ))
            .collect();
        let [a, b, c, d] = VOCAL_BAND_HZ;
        let vocal_band = (0..bins)
            .map(|k| raised_cosine(hz(k), a, b) * (1.0 - raised_cosine(hz(k), c, d)))
            .collect();
        let zeros = |len: usize| vec![0.0f32; len];
        let czeros = || vec![Complex32::default(); n];
        Self {
            n,
            hop,
            bins,
            forward,
            inverse,
            scratch: vec![Complex32::default(); scratch_len],
            window,
            low,
            vocal_band,
            input: std::array::from_fn(|_| zeros(n)),
            spectrum: czeros(),
            stem_spectra: std::array::from_fn(|_| czeros()),
            magnitude: zeros(bins),
            history: zeros(bins * TIME_MEDIAN),
            history_at: 0,
            overlap: std::array::from_fn(|_| std::array::from_fn(|_| zeros(n))),
            ready: std::array::from_fn(|_| std::array::from_fn(|_| zeros(hop))),
            pos: 0,
        }
    }

    /// Delay between an input sample and its appearance in the stems.
    pub fn latency(&self) -> usize {
        self.n
    }

    /// Clear all signal state without reallocating.
    pub fn reset(&mut self) {
        self.input.iter_mut().for_each(|b| b.fill(0.0));
        self.history.fill(0.0);
        self.history_at = 0;
        for stem in 0..STEMS {
            for ch in 0..2 {
                self.overlap[stem][ch].fill(0.0);
                self.ready[stem][ch].fill(0.0);
            }
        }
        self.pos = 0;
    }

    /// Push one stereo sample, get the four stems for the sample `latency()` ago.
    pub fn process_sample(&mut self, left: f32, right: f32) -> StemFrame {
        let out: StemFrame =
            std::array::from_fn(|s| [self.ready[s][0][self.pos], self.ready[s][1][self.pos]]);
        // Non-finite input would poison the history and overlap buffers.
        let clean = |x: f32| if x.is_finite() { x } else { 0.0 };
        let at = self.n - self.hop + self.pos;
        self.input[0][at] = clean(left);
        self.input[1][at] = clean(right);
        self.pos += 1;
        if self.pos == self.hop {
            self.pos = 0;
            self.process_frame();
        }
        out
    }

    fn process_frame(&mut self) {
        let (n, hop, bins) = (self.n, self.hop, self.bins);

        // Both real channels share one complex FFT (left = re, right = im).
        for i in 0..n {
            self.spectrum[i] = Complex32::new(self.input[0][i], self.input[1][i]) * self.window[i];
        }
        for ch in &mut self.input {
            ch.copy_within(hop.., 0);
        }
        self.forward
            .process_with_scratch(&mut self.spectrum, &mut self.scratch);

        let split = |spec: &[Complex32], k: usize| {
            let a = spec[k];
            let b = spec[(n - k) % n].conj();
            let d = a - b;
            ((a + b) * 0.5, Complex32::new(d.im * 0.5, -d.re * 0.5))
        };

        for k in 0..bins {
            let (l, r) = split(&self.spectrum, k);
            let mag = (l.norm_sqr() + r.norm_sqr()).sqrt();
            self.magnitude[k] = mag;
            self.history[k * TIME_MEDIAN + self.history_at] = mag;
        }
        self.history_at = (self.history_at + 1) % TIME_MEDIAN;

        for k in 0..bins {
            let mut time = [0.0f32; TIME_MEDIAN];
            time.copy_from_slice(&self.history[k * TIME_MEDIAN..(k + 1) * TIME_MEDIAN]);
            let harmonic = median(&mut time);

            let half = FREQ_MEDIAN / 2;
            let mut freq = [0.0f32; FREQ_MEDIAN];
            for (j, v) in freq.iter_mut().enumerate() {
                // Mirror at DC and Nyquist.
                let i = (k as isize + j as isize - half as isize).unsigned_abs();
                *v = self.magnitude[if i < bins { i } else { 2 * (bins - 1) - i }];
            }
            let low = self.low[k];
            let onset = (self.magnitude[k] - harmonic).max(0.0) * low;
            let percussive = median(&mut freq).max(onset);

            let (p2, h2) = (percussive * percussive, harmonic * harmonic);
            let drum_mask = if p2 + h2 > 1e-20 { p2 / (p2 + h2) } else { 0.0 };

            let (l, r) = split(&self.spectrum, k);
            let energy = l.norm_sqr() + r.norm_sqr();
            // 1 for identical channels, 0 for hard-panned or anti-phase content.
            let coherence = if energy > 1e-20 {
                (2.0 * (l * r.conj()).re / energy).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let centre = coherence.powi(4) * self.vocal_band[k];

            let tonal = 1.0 - drum_mask;
            let upper = tonal * (1.0 - low);
            let vocal = (l + r) * (0.5 * upper * centre);

            let mut stems = [(Complex32::default(), Complex32::default()); STEMS];
            stems[DRUMS] = (l * drum_mask, r * drum_mask);
            stems[BASS] = (l * (tonal * low), r * (tonal * low));
            stems[VOCALS] = (vocal, vocal);
            stems[OTHER] = (l * upper - vocal, r * upper - vocal);

            // Re-pack as L + jR with Hermitian symmetry for a single inverse FFT.
            let j = Complex32::new(0.0, 1.0);
            for (spec, (sl, sr)) in self.stem_spectra.iter_mut().zip(stems) {
                spec[k] = sl + j * sr;
                if k > 0 && k < bins - 1 {
                    spec[n - k] = sl.conj() + j * sr.conj();
                }
            }
        }

        // Squared sqrt-Hann at 75% overlap sums to 2; the inverse FFT is unscaled.
        let scale = 1.0 / (2.0 * n as f32);
        for s in 0..STEMS {
            self.inverse
                .process_with_scratch(&mut self.stem_spectra[s], &mut self.scratch);
            for ch in 0..2 {
                let acc = &mut self.overlap[s][ch];
                for (i, v) in acc.iter_mut().enumerate() {
                    let y = self.stem_spectra[s][i];
                    let y = if ch == 0 { y.re } else { y.im };
                    *v += y * self.window[i] * scale;
                }
                self.ready[s][ch].copy_from_slice(&acc[..hop]);
                acc.copy_within(hop.., 0);
                acc[n - hop..].fill(0.0);
            }
        }
    }
}

/// Offline helper: separate whole buffers, latency-compensated to the input length.
pub fn separate_offline(sample_rate: u32, left: &[f32], right: &[f32]) -> [[Vec<f32>; 2]; STEMS] {
    assert_eq!(left.len(), right.len(), "channel lengths differ");
    let mut sep = Separator::new(sample_rate);
    let latency = sep.latency();
    let mut out: [[Vec<f32>; 2]; STEMS] =
        std::array::from_fn(|_| std::array::from_fn(|_| Vec::with_capacity(left.len())));
    for i in 0..left.len() + latency {
        let frame = sep.process_sample(
            left.get(i).copied().unwrap_or(0.0),
            right.get(i).copied().unwrap_or(0.0),
        );
        if i >= latency {
            for s in 0..STEMS {
                out[s][0].push(frame[s][0]);
                out[s][1].push(frame[s][1]);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::TAU;

    const SR: u32 = 48_000;
    const LEN: usize = SR as usize * 4;

    fn t(i: usize) -> f32 {
        i as f32 / SR as f32
    }

    /// Decaying pitch-swept sine with a short noise click, twice per second.
    fn kick() -> [Vec<f32>; 2] {
        let mut seed = 0x1234_5678u32;
        let x: Vec<f32> = (0..LEN)
            .map(|i| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                let noise = seed as f32 / u32::MAX as f32 * 2.0 - 1.0;
                let tt = t(i) % 0.5;
                let phase = TAU * (55.0 * tt + 2.0 * (1.0 - (-tt * 40.0).exp()));
                0.8 * (-tt * 30.0).exp() * phase.sin() + 0.5 * (-tt * 600.0).exp() * noise
            })
            .collect();
        [x.clone(), x]
    }

    fn bass() -> [Vec<f32>; 2] {
        let x: Vec<f32> = (0..LEN).map(|i| 0.5 * (TAU * 70.0 * t(i)).sin()).collect();
        [x.clone(), x]
    }

    fn vocal() -> [Vec<f32>; 2] {
        let x: Vec<f32> = (0..LEN)
            .map(|i| {
                let ph = TAU * 440.0 * t(i) + 0.8 * (TAU * 5.0 * t(i)).sin();
                0.3 * ph.sin() + 0.2 * (2.0 * ph).sin() + 0.1 * (3.0 * ph).sin()
            })
            .collect();
        [x.clone(), x]
    }

    fn side_pad() -> [Vec<f32>; 2] {
        let tone = |i: usize, f: f32| (TAU * f * t(i)).sin();
        let l: Vec<f32> = (0..LEN)
            .map(|i| 0.2 * (tone(i, 660.0) + tone(i, 990.0) + tone(i, 1320.0)))
            .collect();
        let r = l.iter().map(|x| -x).collect();
        [l, r]
    }

    fn energy(x: &[Vec<f32>; 2]) -> f64 {
        // Skip the first second while the median history fills.
        x.iter()
            .flat_map(|c| &c[SR as usize..])
            .map(|&v| (v as f64) * (v as f64))
            .sum()
    }

    /// Fraction of the summed stem energy landing in each stem.
    fn shares(x: &[Vec<f32>; 2]) -> [f64; STEMS] {
        let stems = separate_offline(SR, &x[0], &x[1]);
        let e: [f64; STEMS] = std::array::from_fn(|s| energy(&stems[s]));
        let total: f64 = e.iter().sum();
        e.map(|v| v / total)
    }

    fn assert_dominant(name: &str, x: [Vec<f32>; 2], stem: usize, min: f64) {
        let s = shares(&x);
        println!(
            "{name}: vocals {:.3} drums {:.3} bass {:.3} other {:.3}",
            s[0], s[1], s[2], s[3]
        );
        assert!(
            s[stem] > min,
            "{name}: expected stem {stem} > {min}, got {s:?}"
        );
    }

    #[test]
    fn kick_goes_to_drums() {
        assert_dominant("kick", kick(), DRUMS, 0.75);
    }

    #[test]
    fn sustained_low_tone_goes_to_bass() {
        assert_dominant("bass", bass(), BASS, 0.9);
    }

    #[test]
    fn centred_voice_goes_to_vocals() {
        assert_dominant("vocal", vocal(), VOCALS, 0.85);
    }

    #[test]
    fn wide_pad_goes_to_other() {
        assert_dominant("pad", side_pad(), OTHER, 0.9);
    }

    #[test]
    fn full_mix_stems_follow_their_sources() {
        let sources = [vocal(), kick(), bass(), side_pad()];
        let mix: [Vec<f32>; 2] = std::array::from_fn(|c| {
            (0..LEN)
                .map(|i| sources.iter().map(|s| s[c][i]).sum())
                .collect()
        });
        let stems = separate_offline(SR, &mix[0], &mix[1]);
        for (s, stem) in stems.iter().enumerate() {
            let corr: [f64; STEMS] = std::array::from_fn(|j| {
                let dot: f64 = (0..2)
                    .flat_map(|c| (SR as usize..LEN).map(move |i| (c, i)))
                    .map(|(c, i)| stem[c][i] as f64 * sources[j][c][i] as f64)
                    .sum();
                dot / (energy(stem) * energy(&sources[j])).sqrt()
            });
            println!("stem {s} correlation with sources: {corr:.3?}");
            for (j, &other) in corr.iter().enumerate() {
                if j != s {
                    assert!(
                        corr[s] > 2.0 * other.abs(),
                        "stem {s} vs source {j}: {corr:?}"
                    );
                }
            }
            assert!(corr[s] > 0.7, "stem {s}: {corr:?}");
        }
    }

    #[test]
    fn stems_sum_to_delayed_input() {
        for sr in [44_100, 48_000, 96_000, 192_000] {
            let mix: [Vec<f32>; 2] = std::array::from_fn(|c| {
                let (v, k, p) = (vocal(), kick(), side_pad());
                (0..LEN / 2)
                    .map(|i| v[c][i] + k[c][i] + 0.5 * p[c][i] + 0.1 * c as f32 * k[0][i])
                    .collect()
            });
            let stems = separate_offline(sr, &mix[0], &mix[1]);
            for c in 0..2 {
                let worst = (0..mix[c].len())
                    .map(|i| (stems.iter().map(|s| s[c][i]).sum::<f32>() - mix[c][i]).abs())
                    .fold(0.0f32, f32::max);
                assert!(
                    worst < 1e-4,
                    "sr {sr} channel {c}: reconstruction error {worst}"
                );
            }
        }
    }

    #[test]
    fn streaming_latency_matches_report() {
        let mut sep = Separator::new(SR);
        let latency = sep.latency();
        let mut peak_at = (0, 0.0f32);
        for i in 0..latency * 3 {
            let x = if i == 100 { 1.0 } else { 0.0 };
            let sum: f32 = sep.process_sample(x, x).iter().map(|s| s[0]).sum();
            if sum.abs() > peak_at.1 {
                peak_at = (i, sum.abs());
            }
        }
        assert_eq!(peak_at.0, 100 + latency);
        assert!((peak_at.1 - 1.0).abs() < 1e-4);
    }

    #[test]
    fn non_finite_input_does_not_stick() {
        let mut sep = Separator::new(SR);
        sep.process_sample(f32::NAN, f32::INFINITY);
        for _ in 0..sep.latency() * 2 {
            let f = sep.process_sample(0.1, -0.1);
            assert!(f.iter().flatten().all(|v| v.is_finite()));
        }
    }
}
