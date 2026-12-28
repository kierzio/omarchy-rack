//! Read-only observation of sched_ext, CPU utilisation and scheduler maps.

use std::fs;
use std::io;
use std::path::Path;

use serde::Serialize;

use crate::bpf_loader::{Class, HIST_MAP, NR_BUCKETS, NR_CLASSES, PinnedMap, STATS_MAP};

pub const SCHED_EXT_SYSFS: &str = "/sys/kernel/sched_ext";
pub const PIN_DIR: &str = "/sys/fs/bpf/kernel-warp";
pub const OPS_NAME: &str = "kernel_warp";

/// Number of u64 fields in `struct cpu_stats`.
pub const STATS_WORDS: usize = 11 + 3 * NR_CLASSES;
const LAT_MAX_FIRST: usize = 11 + 2 * NR_CLASSES;

#[derive(Debug, Clone, Default, Serialize)]
pub struct SchedExtStatus {
    pub supported: bool,
    pub state: Option<String>,
    pub ops: Option<String>,
    pub nr_rejected: Option<u64>,
    pub switch_all: Option<bool>,
    pub enable_seq: Option<u64>,
}

impl SchedExtStatus {
    pub fn read() -> Self {
        Self::read_from(Path::new(SCHED_EXT_SYSFS))
    }

    pub fn read_from(root: &Path) -> Self {
        let text = |rel: &str| {
            fs::read_to_string(root.join(rel))
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        };
        let number = |rel: &str| text(rel).and_then(|s| s.parse::<u64>().ok());
        Self {
            supported: root.join("state").exists(),
            state: text("state"),
            ops: text("root/ops"),
            nr_rejected: number("nr_rejected"),
            switch_all: number("switch_all").map(|v| v != 0),
            enable_seq: number("enable_seq"),
        }
    }

    /// True while any sched_ext scheduler is enabled or changing state.
    pub fn is_busy(&self) -> bool {
        self.state.as_deref().is_some_and(|s| s != "disabled")
    }

    pub fn is_kernel_warp(&self) -> bool {
        self.ops.as_deref() == Some(OPS_NAME)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuTimes {
    pub cpu: usize,
    pub busy: u64,
    pub total: u64,
}

/// Parse the per-CPU lines of `/proc/stat`.
pub fn parse_proc_stat(text: &str) -> Vec<CpuTimes> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_ascii_whitespace();
            let cpu = fields.next()?.strip_prefix("cpu")?.parse().ok()?;
            // user nice system idle iowait irq softirq steal; guest time is
            // already counted in user.
            let v: Vec<u64> = fields.take(8).filter_map(|f| f.parse().ok()).collect();
            if v.len() < 4 {
                return None;
            }
            let total: u64 = v.iter().sum();
            let idle = v[3] + v.get(4).copied().unwrap_or(0);
            Some(CpuTimes {
                cpu,
                busy: total - idle,
                total,
            })
        })
        .collect()
}

pub fn read_cpu_times() -> io::Result<Vec<CpuTimes>> {
    Ok(parse_proc_stat(&fs::read_to_string("/proc/stat")?))
}

/// Busy percentage per CPU id between two samples.
pub fn utilization(before: &[CpuTimes], after: &[CpuTimes]) -> Vec<(usize, f64)> {
    after
        .iter()
        .filter_map(|a| {
            let b = before.iter().find(|b| b.cpu == a.cpu)?;
            let total = a.total.saturating_sub(b.total);
            let busy = a.busy.saturating_sub(b.busy);
            let pct = if total == 0 {
                0.0
            } else {
                (busy as f64 * 100.0 / total as f64).min(100.0)
            };
            Some((a.cpu, pct))
        })
        .collect()
}

/// Mean utilisation of the CPUs in `ids`, or `None` if none were sampled.
pub fn mean_utilization(util: &[(usize, f64)], ids: &[usize]) -> Option<f64> {
    let values: Vec<f64> = util
        .iter()
        .filter(|(cpu, _)| ids.contains(cpu))
        .map(|&(_, u)| u)
        .collect();
    (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64)
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Counters {
    pub direct: u64,
    pub enqueued: [u64; NR_CLASSES],
    pub dispatched: [u64; NR_CLASSES],
    pub preempt_kicks: u64,
    pub overflow_to_pcore: u64,
    pub spill_to_ecore: u64,
    pub starvation_rescues: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Latency {
    pub class: &'static str,
    pub samples: u64,
    pub avg_us: f64,
    /// Upper bound of the histogram bucket holding the percentile.
    pub p50_us: u64,
    pub p99_us: u64,
    pub max_us: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    pub counters: Counters,
    pub latency: Vec<Latency>,
}

/// Upper bound in microseconds of the bucket containing percentile `pct`.
/// Bucket 0 is below 1 us, bucket n covers `[2^(n-1), 2^n)` us.
pub fn percentile_us(histogram: &[u64], pct: u64) -> u64 {
    let total: u64 = histogram.iter().sum();
    if total == 0 {
        return 0;
    }
    let rank = (u128::from(total) * u128::from(pct)).div_ceil(100).max(1);
    let mut seen = 0u128;
    for (bucket, &count) in histogram.iter().enumerate() {
        seen += u128::from(count);
        if seen >= rank {
            return 1u64 << bucket;
        }
    }
    1u64 << (histogram.len() - 1)
}

/// Turn raw summed map values into a readable snapshot.
pub fn decode_snapshot(stats: &[u64], histograms: &[[u64; NR_BUCKETS]; NR_CLASSES]) -> Snapshot {
    let word = |i: usize| stats.get(i).copied().unwrap_or(0);
    let triple = |at: usize| std::array::from_fn(|i| word(at + i));
    let counters = Counters {
        direct: word(0),
        enqueued: triple(1),
        dispatched: triple(4),
        preempt_kicks: word(7),
        overflow_to_pcore: word(8),
        spill_to_ecore: word(9),
        starvation_rescues: word(10),
    };
    let latency = Class::ALL
        .iter()
        .enumerate()
        .map(|(i, class)| {
            let samples = word(11 + i);
            let sum_ns = word(11 + NR_CLASSES + i);
            Latency {
                class: class.name(),
                samples,
                avg_us: if samples == 0 {
                    0.0
                } else {
                    sum_ns as f64 / samples as f64 / 1_000.0
                },
                p50_us: percentile_us(&histograms[i], 50),
                p99_us: percentile_us(&histograms[i], 99),
                max_us: word(LAT_MAX_FIRST + i) / 1_000,
            }
        })
        .collect();
    Snapshot { counters, latency }
}

/// Read the maps pinned by a running `kernel-warp run`. Returns `Ok(None)`
/// when kernel-warp is not the active scheduler.
pub fn read_snapshot(status: &SchedExtStatus) -> io::Result<Option<Snapshot>> {
    if !status.is_kernel_warp() {
        return Ok(None);
    }
    let dir = Path::new(PIN_DIR);
    let stats = PinnedMap::open(&dir.join(STATS_MAP))?
        .sum_percpu(0, STATS_WORDS, |i| i >= LAT_MAX_FIRST)?;

    let hist_map = PinnedMap::open(&dir.join(HIST_MAP))?;
    let mut histograms = [[0u64; NR_BUCKETS]; NR_CLASSES];
    for (class, histogram) in histograms.iter_mut().enumerate() {
        for (bucket, slot) in histogram.iter_mut().enumerate() {
            let key = (class * NR_BUCKETS + bucket) as u32;
            *slot = hist_map.sum_percpu(key, 1, |_| false)?[0];
        }
    }
    Ok(Some(decode_snapshot(&stats, &histograms)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_stat_skips_aggregate_and_counts_iowait_as_idle() {
        let text = "cpu  9 9 9 9 9 9 9 9\ncpu0 10 0 10 70 10 0 0 0 5 0\nintr 1\n";
        assert_eq!(
            parse_proc_stat(text),
            [CpuTimes {
                cpu: 0,
                busy: 20,
                total: 100
            }]
        );
    }

    #[test]
    fn utilisation_between_samples() {
        let a = [CpuTimes {
            cpu: 0,
            busy: 10,
            total: 100,
        }];
        let b = [CpuTimes {
            cpu: 0,
            busy: 60,
            total: 200,
        }];
        let u = utilization(&a, &b);
        assert_eq!(u, [(0, 50.0)]);
        assert_eq!(utilization(&a, &a), [(0, 0.0)]);
        assert_eq!(mean_utilization(&u, &[0]), Some(50.0));
        assert_eq!(mean_utilization(&u, &[7]), None);
    }

    #[test]
    fn percentiles_from_log2_histogram() {
        let mut h = [0u64; NR_BUCKETS];
        assert_eq!(percentile_us(&h, 99), 0);
        h[1] = 98; // [1, 2) us
        h[10] = 2; // [512, 1024) us
        assert_eq!(percentile_us(&h, 50), 2);
        assert_eq!(percentile_us(&h, 99), 1024);
    }

    #[test]
    fn snapshot_decodes_field_order() {
        let stats: Vec<u64> = (0..STATS_WORDS as u64).map(|i| i * 1000).collect();
        let s = decode_snapshot(&stats, &[[0; NR_BUCKETS]; NR_CLASSES]);
        assert_eq!(s.counters.enqueued, [1000, 2000, 3000]);
        assert_eq!(s.counters.starvation_rescues, 10_000);
        assert_eq!(s.latency[0].samples, 11_000);
        assert_eq!(s.latency[2].max_us, 19);
    }

    #[test]
    fn reads_fake_sysfs() {
        let dir = std::env::temp_dir().join(format!("kw-scx-{}", std::process::id()));
        fs::create_dir_all(dir.join("root")).unwrap();
        fs::write(dir.join("state"), "enabled\n").unwrap();
        fs::write(dir.join("root/ops"), "kernel_warp\n").unwrap();
        fs::write(dir.join("nr_rejected"), "3\n").unwrap();
        let s = SchedExtStatus::read_from(&dir);
        fs::remove_dir_all(&dir).unwrap();
        assert!(s.supported && s.is_busy() && s.is_kernel_warp());
        assert_eq!(s.nr_rejected, Some(3));
        assert!(!SchedExtStatus::read_from(Path::new("/nonexistent")).supported);
    }
}
