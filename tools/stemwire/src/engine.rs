//! Separator + mixer + meters: what runs inside one plugin instance.

use crate::separator::Separator;
use crate::shm::ShmState;
use crate::STEMS;

const GAIN_SMOOTHING_S: f32 = 0.01;
const RMS_WINDOW_S: f32 = 0.1;
const PEAK_FALL_S: f32 = 0.3;

pub struct Engine {
    separator: Separator,
    sample_rate: u32,
    smoothing: f32,
    gains: [f32; STEMS],
    targets: [f32; STEMS],
    mean_square: [f32; STEMS],
    peak: [f32; STEMS],
    block_square: [f32; STEMS],
    block_peak: [f32; STEMS],
    block_len: usize,
}

impl Engine {
    pub fn new(sample_rate: u32) -> Self {
        let sr = sample_rate.max(1);
        Self {
            separator: Separator::new(sr),
            sample_rate: sr,
            smoothing: 1.0 - (-1.0 / (GAIN_SMOOTHING_S * sr as f32)).exp(),
            gains: [1.0; STEMS],
            targets: [1.0; STEMS],
            mean_square: [0.0; STEMS],
            peak: [0.0; STEMS],
            block_square: [0.0; STEMS],
            block_peak: [0.0; STEMS],
            block_len: 0,
        }
    }

    pub fn latency(&self) -> usize {
        self.separator.latency()
    }

    pub fn reset(&mut self) {
        self.separator.reset();
        self.gains = self.targets;
        self.mean_square = [0.0; STEMS];
        self.peak = [0.0; STEMS];
    }

    /// Latch the controls for the coming block.
    pub fn begin_block(&mut self, controls: Option<&ShmState>) {
        if let Some(c) = controls {
            self.targets = c.linear_gains();
        }
        self.block_square = [0.0; STEMS];
        self.block_peak = [0.0; STEMS];
        self.block_len = 0;
    }

    pub fn process_sample(&mut self, left: f32, right: f32) -> (f32, f32) {
        let stems = self.separator.process_sample(left, right);
        let (mut l, mut r) = (0.0, 0.0);
        for s in 0..STEMS {
            let delta = self.targets[s] - self.gains[s];
            // Snap once close so that unity is exactly unity.
            self.gains[s] = if delta.abs() < 1e-4 {
                self.targets[s]
            } else {
                self.gains[s] + delta * self.smoothing
            };
            let (sl, sr) = (stems[s][0] * self.gains[s], stems[s][1] * self.gains[s]);
            l += sl;
            r += sr;
            self.block_square[s] += 0.5 * (sl * sl + sr * sr);
            self.block_peak[s] = self.block_peak[s].max(sl.abs()).max(sr.abs());
        }
        self.block_len += 1;
        (l, r)
    }

    /// Publish post-fader meters for the block just processed.
    pub fn end_block(&mut self, controls: Option<&ShmState>) {
        if self.block_len == 0 {
            return;
        }
        let dt = self.block_len as f32 / self.sample_rate as f32;
        let (keep, fall) = ((-dt / RMS_WINDOW_S).exp(), (-dt / PEAK_FALL_S).exp());
        for s in 0..STEMS {
            let mean = self.block_square[s] / self.block_len as f32;
            self.mean_square[s] = keep * self.mean_square[s] + (1.0 - keep) * mean;
            self.peak[s] = self.block_peak[s].max(self.peak[s] * fall);
            // Avoid decaying into denormals during long silences.
            if self.mean_square[s] < 1e-20 {
                self.mean_square[s] = 0.0;
            }
            if self.peak[s] < 1e-10 {
                self.peak[s] = 0.0;
            }
        }
        if let Some(c) = controls {
            for s in 0..STEMS {
                c.set_meter(s, self.mean_square[s].sqrt(), self.peak[s]);
            }
            c.set_sample_rate(self.sample_rate);
            c.count_callback();
        }
    }
}
