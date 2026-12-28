//! Zero-latency stereo FIR convolver.
//!
//! The first [`BLOCK`] taps run as a direct-form FIR. Everything after them runs
//! as a uniform partitioned overlap-save convolution in the frequency domain.
//! Because tail partition `p >= 1` only needs input that is at least one block
//! old, the tail output of a block can be computed before the block's first
//! sample arrives: the convolver adds no latency and accepts any buffer size.
//!
//! All memory is allocated in [`StereoConvolver::new`]. Processing, and
//! replacing the impulse response through [`StereoConvolver::begin_swap`],
//! never touch the heap.

use std::sync::Arc;

use rustfft::{num_complex::Complex32, Fft, FftPlanner};

/// Partition size in samples.
pub const BLOCK: usize = 128;
const FFT_LEN: usize = 2 * BLOCK;
/// Non-redundant bins of a real signal's spectrum.
const BINS: usize = BLOCK + 1;
/// Partitions transformed per block while loading a new filter.
const LOAD_PER_BLOCK: usize = 16;
/// Length of the crossfade between the old and the new filter.
pub const CROSSFADE: usize = 1024;

struct Plan {
    forward: Arc<dyn Fft<f32>>,
    inverse: Arc<dyn Fft<f32>>,
    work: Vec<Complex32>,
    scratch: Vec<Complex32>,
}

/// One channel's impulse response, prepared for processing.
struct Filter {
    /// First `BLOCK` taps in reverse order.
    head: Vec<f32>,
    /// Spectra of partitions 1.., `BINS` values each.
    tail: Vec<Complex32>,
    partitions: usize,
}

impl Filter {
    fn identity(max_partitions: usize) -> Self {
        let mut head = vec![0.0; BLOCK];
        head[BLOCK - 1] = 1.0;
        Self {
            head,
            tail: vec![Complex32::default(); max_partitions * BINS],
            partitions: 0,
        }
    }

    fn set_head(&mut self, taps: &[f32]) {
        self.head.fill(0.0);
        for (i, &t) in taps.iter().take(BLOCK).enumerate() {
            self.head[BLOCK - 1 - i] = t;
        }
        self.partitions = partitions_for(taps.len());
    }

    /// Transform tail partition `index` (0 is the second block of the filter).
    fn set_partition(&mut self, index: usize, taps: &[f32], plan: &mut Plan) {
        let start = (index + 1) * BLOCK;
        let end = (start + BLOCK).min(taps.len());
        plan.work.fill(Complex32::default());
        for (w, &t) in plan.work.iter_mut().zip(&taps[start..end]) {
            w.re = t;
        }
        plan.forward
            .process_with_scratch(&mut plan.work, &mut plan.scratch);
        self.tail[index * BINS..(index + 1) * BINS].copy_from_slice(&plan.work[..BINS]);
    }
}

fn partitions_for(taps: usize) -> usize {
    taps.saturating_sub(BLOCK).div_ceil(BLOCK)
}

/// Per-channel signal history. Independent of the filter, so a new filter
/// produces exact output from its very first sample.
struct Channel {
    /// Doubled ring buffer of the last `BLOCK` inputs.
    history: Vec<f32>,
    /// Previous and current input block, the overlap-save frame.
    frame: Vec<f32>,
    /// Frequency-domain delay line of past frame spectra.
    fdl: Vec<Complex32>,
    /// Precomputed tail output for the current block, per filter bank.
    tail: [Vec<f32>; 2],
}

impl Channel {
    fn new(max_partitions: usize) -> Self {
        Self {
            history: vec![0.0; 2 * BLOCK],
            frame: vec![0.0; FFT_LEN],
            fdl: vec![Complex32::default(); max_partitions * BINS],
            tail: [vec![0.0; BLOCK], vec![0.0; BLOCK]],
        }
    }

    fn reset(&mut self) {
        self.history.fill(0.0);
        self.frame.fill(0.0);
        self.fdl.fill(Complex32::default());
        self.tail[0].fill(0.0);
        self.tail[1].fill(0.0);
    }

    fn push_spectrum(&mut self, slot: usize, plan: &mut Plan) {
        for (w, &x) in plan.work.iter_mut().zip(&self.frame) {
            *w = Complex32::new(x, 0.0);
        }
        plan.forward
            .process_with_scratch(&mut plan.work, &mut plan.scratch);
        self.fdl[slot * BINS..(slot + 1) * BINS].copy_from_slice(&plan.work[..BINS]);
        self.frame.copy_within(BLOCK.., 0);
    }

    /// Compute the next block's tail contribution for `filter` into bank `bank`.
    fn compute_tail(&mut self, filter: &Filter, bank: usize, newest: usize, plan: &mut Plan) {
        let out = &mut self.tail[bank];
        if filter.partitions == 0 {
            out.fill(0.0);
            return;
        }
        let slots = self.fdl.len() / BINS;
        plan.work.fill(Complex32::default());
        let mut slot = newest;
        for p in 0..filter.partitions {
            let h = &filter.tail[p * BINS..(p + 1) * BINS];
            let x = &self.fdl[slot * BINS..(slot + 1) * BINS];
            for ((acc, &h), &x) in plan.work[..BINS].iter_mut().zip(h).zip(x) {
                acc.re += h.re * x.re - h.im * x.im;
                acc.im += h.re * x.im + h.im * x.re;
            }
            slot = if slot == 0 { slots - 1 } else { slot - 1 };
        }
        for k in 1..BLOCK {
            plan.work[FFT_LEN - k] = plan.work[k].conj();
        }
        plan.inverse
            .process_with_scratch(&mut plan.work, &mut plan.scratch);
        let scale = 1.0 / FFT_LEN as f32;
        for (o, w) in out.iter_mut().zip(&plan.work[BLOCK..]) {
            *o = w.re * scale;
        }
    }
}

#[inline]
fn dot(a: &[f32], b: &[f32]) -> f32 {
    // Independent lanes let the compiler vectorise without reassociating floats.
    let mut acc = [0.0f32; 8];
    for (a, b) in a.chunks_exact(8).zip(b.chunks_exact(8)) {
        for i in 0..8 {
            acc[i] += a[i] * b[i];
        }
    }
    acc.iter().sum()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Idle,
    Loading { next: usize },
    Fading { pos: usize },
}

pub struct StereoConvolver {
    plan: Plan,
    max_taps: usize,
    max_partitions: usize,
    channels: [Channel; 2],
    /// `filters[bank][channel]`
    filters: [[Filter; 2]; 2],
    active: usize,
    state: State,
    /// Taps of the filter being loaded.
    staging: [Vec<f32>; 2],
    staged_len: usize,
    /// Position inside the current block.
    pos: usize,
    /// Delay-line slot of the newest spectrum.
    newest: usize,
}

impl StereoConvolver {
    /// Create a pass-through convolver able to hold `max_taps` per channel.
    pub fn new(max_taps: usize) -> Self {
        let max_taps = max_taps.max(1);
        let max_partitions = partitions_for(max_taps).max(1);
        let mut planner = FftPlanner::new();
        let forward = planner.plan_fft_forward(FFT_LEN);
        let inverse = planner.plan_fft_inverse(FFT_LEN);
        let scratch_len = forward
            .get_inplace_scratch_len()
            .max(inverse.get_inplace_scratch_len());
        let bank = || {
            [
                Filter::identity(max_partitions),
                Filter::identity(max_partitions),
            ]
        };
        Self {
            plan: Plan {
                forward,
                inverse,
                work: vec![Complex32::default(); FFT_LEN],
                scratch: vec![Complex32::default(); scratch_len],
            },
            max_taps,
            max_partitions,
            channels: [Channel::new(max_partitions), Channel::new(max_partitions)],
            filters: [bank(), bank()],
            active: 0,
            state: State::Idle,
            staging: [vec![0.0; max_taps], vec![0.0; max_taps]],
            staged_len: 0,
            pos: 0,
            newest: 0,
        }
    }

    pub fn max_taps(&self) -> usize {
        self.max_taps
    }

    /// True when no filter swap is in progress.
    pub fn is_idle(&self) -> bool {
        self.state == State::Idle
    }

    /// Replace the filter immediately, without a crossfade. Intended for setup.
    ///
    /// Taps beyond [`max_taps`](Self::max_taps) are ignored.
    pub fn set_ir(&mut self, left: &[f32], right: &[f32]) {
        for (ch, taps) in [left, right].into_iter().enumerate() {
            let taps = &taps[..taps.len().min(self.max_taps)];
            let filter = &mut self.filters[self.active][ch];
            filter.set_head(taps);
            for p in 0..filter.partitions {
                filter.set_partition(p, taps, &mut self.plan);
            }
            self.channels[ch].compute_tail(filter, self.active, self.newest, &mut self.plan);
        }
        self.state = State::Idle;
    }

    /// Buffers to fill with new taps before calling [`begin_swap`](Self::begin_swap).
    ///
    /// Must only be written while [`is_idle`](Self::is_idle) is true.
    pub fn staging(&mut self) -> (&mut [f32], &mut [f32]) {
        let [l, r] = &mut self.staging;
        (l, r)
    }

    /// Start a glitch-free swap to the first `taps` values of the staging
    /// buffers. The transform work is spread over several blocks and the output
    /// then crossfades to the new filter. Ignored while a swap is running.
    pub fn begin_swap(&mut self, taps: usize) {
        if self.state != State::Idle {
            return;
        }
        self.staged_len = taps.min(self.max_taps);
        let next = 1 - self.active;
        for ch in 0..2 {
            self.filters[next][ch].set_head(&self.staging[ch][..self.staged_len]);
        }
        self.state = State::Loading { next: 0 };
    }

    /// Forget all signal history, keeping the current filter.
    pub fn reset(&mut self) {
        // Finish a pending swap first so no half-loaded state survives.
        if let State::Loading { next } = self.state {
            self.load_partitions(next, self.max_partitions);
            self.active = 1 - self.active;
        } else if let State::Fading { .. } = self.state {
            self.active = 1 - self.active;
        }
        self.state = State::Idle;
        self.channels[0].reset();
        self.channels[1].reset();
        self.pos = 0;
        self.newest = 0;
    }

    fn load_partitions(&mut self, from: usize, count: usize) -> bool {
        let bank = 1 - self.active;
        let total = partitions_for(self.staged_len);
        let to = (from + count).min(total);
        for p in from..to {
            for ch in 0..2 {
                self.filters[bank][ch].set_partition(
                    p,
                    &self.staging[ch][..self.staged_len],
                    &mut self.plan,
                );
            }
        }
        to >= total
    }

    fn finish_block(&mut self) {
        self.pos = 0;
        self.newest = (self.newest + 1) % self.max_partitions;
        for ch in &mut self.channels {
            ch.push_spectrum(self.newest, &mut self.plan);
        }

        match self.state {
            State::Loading { next } => {
                if self.load_partitions(next, LOAD_PER_BLOCK) {
                    self.state = State::Fading { pos: 0 };
                } else {
                    self.state = State::Loading {
                        next: next + LOAD_PER_BLOCK,
                    };
                }
            }
            State::Fading { pos } if pos >= CROSSFADE => {
                self.active = 1 - self.active;
                self.state = State::Idle;
            }
            _ => {}
        }

        let fading = matches!(self.state, State::Fading { .. });
        for ch in 0..2 {
            let a = self.active;
            self.channels[ch].compute_tail(&self.filters[a][ch], a, self.newest, &mut self.plan);
            if fading {
                let b = 1 - a;
                self.channels[ch].compute_tail(
                    &self.filters[b][ch],
                    b,
                    self.newest,
                    &mut self.plan,
                );
            }
        }
    }

    /// Convolve one stereo frame.
    #[inline]
    pub fn process_frame(&mut self, left: f32, right: f32) -> (f32, f32) {
        let pos = self.pos;
        let input = [left, right];
        let mut out = [0.0f32; 2];
        let a = self.active;
        let mix = match self.state {
            State::Fading { pos } => Some((pos as f32 / CROSSFADE as f32).min(1.0)),
            _ => None,
        };
        for ch in 0..2 {
            let c = &mut self.channels[ch];
            c.history[pos] = input[ch];
            c.history[pos + BLOCK] = input[ch];
            c.frame[BLOCK + pos] = input[ch];
            // Oldest to newest of the last BLOCK samples.
            let window = &c.history[pos + 1..pos + 1 + BLOCK];
            let mut y = dot(window, &self.filters[a][ch].head) + c.tail[a][pos];
            if let Some(g) = mix {
                let z = dot(window, &self.filters[1 - a][ch].head) + c.tail[1 - a][pos];
                y += g * (z - y);
            }
            out[ch] = y;
        }
        if let State::Fading { pos } = &mut self.state {
            *pos += 1;
        }
        self.pos += 1;
        if self.pos == BLOCK {
            self.finish_block();
        }
        (out[0], out[1])
    }

    /// Convolve whole buffers. All four slices must have the same length.
    pub fn process(&mut self, in_l: &[f32], in_r: &[f32], out_l: &mut [f32], out_r: &mut [f32]) {
        assert!(in_l.len() == in_r.len() && in_l.len() == out_l.len() && in_l.len() == out_r.len());
        for i in 0..in_l.len() {
            (out_l[i], out_r[i]) = self.process_frame(in_l[i], in_r[i]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> f32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 40) as f32 / (1u64 << 23) as f32 - 1.0
        }
        fn noise(&mut self, n: usize) -> Vec<f32> {
            (0..n).map(|_| self.next()).collect()
        }
    }

    fn decaying_ir(rng: &mut Rng, taps: usize) -> Vec<f32> {
        let mut h: Vec<f32> = (0..taps)
            .map(|i| rng.next() * (-6.0 * i as f32 / taps as f32).exp())
            .collect();
        let norm = h.iter().map(|v| v * v).sum::<f32>().sqrt();
        h.iter_mut().for_each(|v| *v /= norm);
        h
    }

    /// Reference time-domain convolution in double precision.
    fn naive(h: &[f32], x: &[f32]) -> Vec<f32> {
        (0..x.len())
            .map(|n| {
                (0..h.len().min(n + 1))
                    .map(|k| h[k] as f64 * x[n - k] as f64)
                    .sum::<f64>() as f32
            })
            .collect()
    }

    fn rmse(a: &[f32], b: &[f32]) -> f64 {
        assert_eq!(a.len(), b.len());
        (a.iter()
            .zip(b)
            .map(|(&a, &b)| (a as f64 - b as f64).powi(2))
            .sum::<f64>()
            / a.len() as f64)
            .sqrt()
    }

    /// Run with irregular buffer sizes, as a real host would.
    fn run(c: &mut StereoConvolver, l: &[f32], r: &[f32]) -> (Vec<f32>, Vec<f32>) {
        let sizes = [1, 17, 128, 64, 1024, 3, 255, 129, 512, 127];
        let (mut ol, mut or) = (vec![0.0; l.len()], vec![0.0; r.len()]);
        let (mut at, mut i) = (0, 0);
        while at < l.len() {
            let end = (at + sizes[i % sizes.len()]).min(l.len());
            c.process(&l[at..end], &r[at..end], &mut ol[at..end], &mut or[at..end]);
            at = end;
            i += 1;
        }
        (ol, or)
    }

    #[test]
    fn matches_naive_convolution_for_many_lengths() {
        let mut rng = Rng(0x1234_5678);
        for taps in [1, 5, 127, 128, 129, 255, 256, 257, 1000, 4096, 16_384] {
            let (hl, hr) = (decaying_ir(&mut rng, taps), decaying_ir(&mut rng, taps));
            let n = taps + 3000;
            let (xl, xr) = (rng.noise(n), rng.noise(n));
            let mut c = StereoConvolver::new(16_384);
            c.set_ir(&hl, &hr);
            let (yl, yr) = run(&mut c, &xl, &xr);
            let (el, er) = (rmse(&yl, &naive(&hl, &xl)), rmse(&yr, &naive(&hr, &xr)));
            assert!(el < 1e-4 && er < 1e-4, "taps={taps} rmse={el:e}/{er:e}");
        }
    }

    #[test]
    fn impulse_response_is_reproduced() {
        let mut rng = Rng(99);
        let (hl, hr) = (decaying_ir(&mut rng, 16_384), decaying_ir(&mut rng, 5000));
        let mut c = StereoConvolver::new(16_384);
        c.set_ir(&hl, &hr);
        let mut x = vec![0.0; 17_000];
        x[0] = 1.0;
        let (yl, yr) = run(&mut c, &x, &x);
        let mut want_r = hr.clone();
        want_r.resize(17_000, 0.0);
        let mut want_l = hl.clone();
        want_l.resize(17_000, 0.0);
        assert!(rmse(&yl, &want_l) < 1e-6);
        assert!(rmse(&yr, &want_r) < 1e-6);
    }

    #[test]
    fn new_convolver_and_unit_impulse_are_transparent() {
        let mut rng = Rng(7);
        let x = rng.noise(2000);
        let mut c = StereoConvolver::new(1024);
        assert_eq!(run(&mut c, &x, &x).0, x);
        c.reset();
        c.set_ir(&[1.0], &[1.0]);
        assert_eq!(run(&mut c, &x, &x).1, x);
    }

    #[test]
    fn swap_crossfades_and_settles_on_exact_new_filter() {
        let mut rng = Rng(5);
        let old = decaying_ir(&mut rng, 3000);
        let new = decaying_ir(&mut rng, 16_384);
        let x = rng.noise(40_000);
        let mut c = StereoConvolver::new(16_384);
        c.set_ir(&old, &old);

        let mut y = Vec::with_capacity(x.len());
        for (i, &s) in x.iter().enumerate() {
            if i == 5_000 {
                let (l, r) = c.staging();
                l[..new.len()].copy_from_slice(&new);
                r[..new.len()].copy_from_slice(&new);
                c.begin_swap(new.len());
            }
            y.push(c.process_frame(s, s).0);
        }
        assert!(c.is_idle());

        let (want_old, want_new) = (naive(&old, &x), naive(&new, &x));
        assert!(rmse(&y[..5_000], &want_old[..5_000]) < 1e-4);
        assert!(rmse(&y[20_000..], &want_new[20_000..]) < 1e-4);
        // Every sample in between is a convex blend of the two filters' outputs.
        for i in 0..y.len() {
            let lo = want_old[i].min(want_new[i]) - 1e-3;
            let hi = want_old[i].max(want_new[i]) + 1e-3;
            assert!(y[i] >= lo && y[i] <= hi, "glitch at sample {i}");
        }
    }

    #[test]
    fn reset_clears_history_and_keeps_filter() {
        let mut rng = Rng(11);
        let h = decaying_ir(&mut rng, 2000);
        let x = rng.noise(4000);
        let mut c = StereoConvolver::new(4096);
        c.set_ir(&h, &h);
        let first = run(&mut c, &x, &x).0;
        c.reset();
        assert_eq!(run(&mut c, &x, &x).0, first);
    }
}
