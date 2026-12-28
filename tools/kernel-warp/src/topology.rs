//! Hybrid CPU topology detection from sysfs.
//!
//! Signals are tried from most to least authoritative; the first one that is
//! available for every online CPU decides the P/E split:
//!
//! 1. `cpu/cpuN/topology/core_type` (or `cpu/cpuN/core_type`)
//! 2. Intel hybrid PMU lists (`cpu_core/cpus`, `cpu_atom/cpus`)
//! 3. `cpu/cpuN/cpu_capacity` (arm64 and friends)
//! 4. `cpu/cpuN/cpufreq/cpuinfo_max_freq`
//!
//! Capacity and frequency only count as hybrid when a CPU falls clearly below
//! the fastest one, so favoured-core boost differences are not misread.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Serialize;

/// CPUs below this percentage of the best capacity/frequency are E-cores.
const EFFICIENCY_THRESHOLD_PERCENT: u64 = 85;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CoreKind {
    Performance,
    Efficiency,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DetectionSource {
    CoreType,
    HybridPmu,
    CpuCapacity,
    MaxFrequency,
    Homogeneous,
}

#[derive(Debug, Clone, Serialize)]
pub struct Cpu {
    pub id: usize,
    pub kind: CoreKind,
    /// Logical CPUs sharing this physical core, including this one.
    pub thread_siblings: Vec<usize>,
    pub capacity: Option<u64>,
    pub max_freq_khz: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Topology {
    pub source: DetectionSource,
    pub cpus: Vec<Cpu>,
}

impl Topology {
    pub fn detect() -> Result<Self> {
        Self::from_sysfs(Path::new("/sys/devices"))
    }

    /// `devices` is the equivalent of `/sys/devices`.
    pub fn from_sysfs(devices: &Path) -> Result<Self> {
        let cpu_root = devices.join("system/cpu");
        let ids = online_cpus(&cpu_root)?;
        if ids.is_empty() {
            bail!("no online CPUs found under {}", cpu_root.display());
        }

        let mut cpus: Vec<Cpu> = ids
            .iter()
            .map(|&id| {
                let dir = cpu_root.join(format!("cpu{id}"));
                let siblings = read_trimmed(&dir.join("topology/core_cpus_list"))
                    .or_else(|| read_trimmed(&dir.join("topology/thread_siblings_list")))
                    .and_then(|s| parse_cpu_list(&s).ok())
                    .unwrap_or_else(|| vec![id]);
                Cpu {
                    id,
                    kind: CoreKind::Performance,
                    thread_siblings: siblings,
                    capacity: read_u64(&dir.join("cpu_capacity")),
                    max_freq_khz: read_u64(&dir.join("cpufreq/cpuinfo_max_freq")),
                }
            })
            .collect();

        let (source, kinds) = classify(devices, &cpus);
        for (cpu, kind) in cpus.iter_mut().zip(kinds) {
            cpu.kind = kind;
        }

        Ok(Self { source, cpus })
    }

    pub fn ids_of(&self, kind: CoreKind) -> Vec<usize> {
        self.cpus
            .iter()
            .filter(|c| c.kind == kind)
            .map(|c| c.id)
            .collect()
    }

    pub fn is_hybrid(&self) -> bool {
        self.cpus.iter().any(|c| c.kind == CoreKind::Efficiency)
    }

    /// One past the highest online CPU id.
    pub fn nr_cpu_ids(&self) -> usize {
        self.cpus.iter().map(|c| c.id + 1).max().unwrap_or(0)
    }

    pub fn physical_cores(&self, kind: CoreKind) -> usize {
        self.cpus
            .iter()
            .filter(|c| c.kind == kind)
            .map(|c| c.thread_siblings.iter().min().copied().unwrap_or(c.id))
            .collect::<BTreeSet<_>>()
            .len()
    }
}

fn classify(devices: &Path, cpus: &[Cpu]) -> (DetectionSource, Vec<CoreKind>) {
    let cpu_root = devices.join("system/cpu");

    let from_core_type: Option<Vec<CoreKind>> = cpus
        .iter()
        .map(|c| {
            let dir = cpu_root.join(format!("cpu{}", c.id));
            read_trimmed(&dir.join("topology/core_type"))
                .or_else(|| read_trimmed(&dir.join("core_type")))
                .and_then(|s| parse_core_type(&s))
        })
        .collect();
    if let Some(kinds) = from_core_type {
        return (DetectionSource::CoreType, kinds);
    }

    let pmu = |name: &str| {
        read_trimmed(&devices.join(name).join("cpus")).and_then(|s| parse_cpu_list(&s).ok())
    };
    if let (Some(core), Some(atom)) = (pmu("cpu_core"), pmu("cpu_atom"))
        && cpus
            .iter()
            .all(|c| core.contains(&c.id) || atom.contains(&c.id))
    {
        let kinds = cpus
            .iter()
            .map(|c| {
                if atom.contains(&c.id) {
                    CoreKind::Efficiency
                } else {
                    CoreKind::Performance
                }
            })
            .collect();
        return (DetectionSource::HybridPmu, kinds);
    }

    let capacity: Option<Vec<u64>> = cpus.iter().map(|c| c.capacity).collect();
    if let Some(kinds) = capacity.and_then(|v| split_by_threshold(&v)) {
        return (DetectionSource::CpuCapacity, kinds);
    }

    let freq: Option<Vec<u64>> = cpus.iter().map(|c| c.max_freq_khz).collect();
    if let Some(kinds) = freq.and_then(|v| split_by_threshold(&v)) {
        return (DetectionSource::MaxFrequency, kinds);
    }

    (
        DetectionSource::Homogeneous,
        vec![CoreKind::Performance; cpus.len()],
    )
}

fn split_by_threshold(values: &[u64]) -> Option<Vec<CoreKind>> {
    let max = *values.iter().max()?;
    let kinds: Vec<CoreKind> = values
        .iter()
        .map(|&v| {
            if v.saturating_mul(100) < max.saturating_mul(EFFICIENCY_THRESHOLD_PERCENT) {
                CoreKind::Efficiency
            } else {
                CoreKind::Performance
            }
        })
        .collect();
    kinds.contains(&CoreKind::Efficiency).then_some(kinds)
}

fn parse_core_type(s: &str) -> Option<CoreKind> {
    match s.to_ascii_lowercase().as_str() {
        "core" | "intel_core" | "performance" | "0x40" | "64" => Some(CoreKind::Performance),
        "atom" | "intel_atom" | "efficiency" | "0x20" | "32" => Some(CoreKind::Efficiency),
        _ => None,
    }
}

fn online_cpus(cpu_root: &Path) -> Result<Vec<usize>> {
    if let Some(list) = read_trimmed(&cpu_root.join("online")) {
        return parse_cpu_list(&list);
    }
    let mut ids: Vec<usize> = fs::read_dir(cpu_root)
        .with_context(|| format!("cannot read {}", cpu_root.display()))?
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().to_str()?.strip_prefix("cpu")?.parse().ok())
        .collect();
    ids.sort_unstable();
    Ok(ids)
}

/// Parse the kernel's cpulist format, e.g. `0-3,8,10-11`.
pub fn parse_cpu_list(list: &str) -> Result<Vec<usize>> {
    let mut out = Vec::new();
    for part in list.trim().split(',').filter(|p| !p.is_empty()) {
        let (lo, hi) = part.split_once('-').unwrap_or((part, part));
        let lo: usize = lo
            .parse()
            .with_context(|| format!("bad cpu list {list:?}"))?;
        let hi: usize = hi
            .parse()
            .with_context(|| format!("bad cpu list {list:?}"))?;
        if hi < lo || hi >= 1 << 16 {
            bail!("bad cpu range {part:?}");
        }
        out.extend(lo..=hi);
    }
    Ok(out)
}

/// Inverse of [`parse_cpu_list`] for display.
pub fn format_cpu_list(ids: &[usize]) -> String {
    let mut parts = Vec::new();
    let mut iter = ids.iter().copied().peekable();
    while let Some(start) = iter.next() {
        let mut end = start;
        while iter.peek() == Some(&(end + 1)) {
            end += 1;
            iter.next();
        }
        parts.push(if start == end {
            start.to_string()
        } else {
            format!("{start}-{end}")
        });
    }
    parts.join(",")
}

fn read_trimmed(path: &Path) -> Option<String> {
    let s = fs::read_to_string(path).ok()?;
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_owned())
}

fn read_u64(path: &Path) -> Option<u64> {
    read_trimmed(path)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct FakeSysfs(PathBuf);

    impl FakeSysfs {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("kw-topo-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, rel: &str, value: &str) {
            let path = self.0.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, value).unwrap();
        }

        fn cpu(&self, id: usize, siblings: &str, capacity: u64, freq: u64) {
            let base = format!("system/cpu/cpu{id}");
            self.write(&format!("{base}/topology/core_cpus_list"), siblings);
            self.write(&format!("{base}/cpu_capacity"), &capacity.to_string());
            self.write(
                &format!("{base}/cpufreq/cpuinfo_max_freq"),
                &freq.to_string(),
            );
        }
    }

    impl Drop for FakeSysfs {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn cpu_lists_round_trip() {
        let ids = parse_cpu_list("0-3,8,10-11\n").unwrap();
        assert_eq!(ids, [0, 1, 2, 3, 8, 10, 11]);
        assert_eq!(format_cpu_list(&ids), "0-3,8,10-11");
        assert!(parse_cpu_list("").unwrap().is_empty());
        assert!(parse_cpu_list("3-1").is_err());
        assert!(parse_cpu_list("x").is_err());
    }

    #[test]
    fn raptor_lake_style_split_uses_frequency_when_capacity_is_flat() {
        let fs = FakeSysfs::new("rpl");
        fs.write("system/cpu/online", "0-3");
        fs.cpu(0, "0-1", 1024, 5_100_000);
        fs.cpu(1, "0-1", 1024, 5_100_000);
        fs.cpu(2, "2", 1024, 4_100_000);
        fs.cpu(3, "3", 1024, 4_100_000);

        let t = Topology::from_sysfs(&fs.0).unwrap();
        assert_eq!(t.source, DetectionSource::MaxFrequency);
        assert_eq!(t.ids_of(CoreKind::Performance), [0, 1]);
        assert_eq!(t.ids_of(CoreKind::Efficiency), [2, 3]);
        assert_eq!(t.physical_cores(CoreKind::Performance), 1);
        assert_eq!(t.physical_cores(CoreKind::Efficiency), 2);
    }

    #[test]
    fn pmu_lists_take_priority_over_frequency() {
        let fs = FakeSysfs::new("pmu");
        fs.write("system/cpu/online", "0-1");
        fs.cpu(0, "0", 1024, 5_000_000);
        fs.cpu(1, "1", 1024, 5_000_000);
        fs.write("cpu_core/cpus", "0");
        fs.write("cpu_atom/cpus", "1");

        let t = Topology::from_sysfs(&fs.0).unwrap();
        assert_eq!(t.source, DetectionSource::HybridPmu);
        assert_eq!(t.ids_of(CoreKind::Efficiency), [1]);
    }

    #[test]
    fn core_type_is_most_authoritative() {
        let fs = FakeSysfs::new("coretype");
        fs.write("system/cpu/online", "0-1");
        fs.cpu(0, "0", 1024, 5_000_000);
        fs.cpu(1, "1", 1024, 5_000_000);
        fs.write("system/cpu/cpu0/topology/core_type", "intel_atom");
        fs.write("system/cpu/cpu1/topology/core_type", "intel_core");

        let t = Topology::from_sysfs(&fs.0).unwrap();
        assert_eq!(t.source, DetectionSource::CoreType);
        assert_eq!(t.ids_of(CoreKind::Efficiency), [0]);
    }

    #[test]
    fn capacity_split_for_big_little() {
        let fs = FakeSysfs::new("arm");
        fs.write("system/cpu/online", "0-1");
        fs.cpu(0, "0", 446, 1_800_000);
        fs.cpu(1, "1", 1024, 2_400_000);

        let t = Topology::from_sysfs(&fs.0).unwrap();
        assert_eq!(t.source, DetectionSource::CpuCapacity);
        assert_eq!(t.ids_of(CoreKind::Efficiency), [0]);
    }

    #[test]
    fn favoured_core_boost_is_still_homogeneous() {
        let fs = FakeSysfs::new("homog");
        fs.write("system/cpu/online", "0-1");
        fs.cpu(0, "0", 1024, 5_800_000);
        fs.cpu(1, "1", 1024, 5_600_000);

        let t = Topology::from_sysfs(&fs.0).unwrap();
        assert_eq!(t.source, DetectionSource::Homogeneous);
        assert!(!t.is_hybrid());
    }

    #[test]
    fn detects_the_host() {
        let t = Topology::detect().unwrap();
        assert!(!t.cpus.is_empty());
        assert!(!t.ids_of(CoreKind::Performance).is_empty());
    }
}
