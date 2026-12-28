//! Heterogeneous layer-offload and tensor-split planner.
//!
//! llama.cpp orders devices as RPC peers (in `--rpc` order) followed by local
//! GPUs, and assigns contiguous layer ranges to them in that order. The planner
//! emits `--tensor-split` as per-device layer counts in the same order.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::config::{Config, ExpertPlacement};
use crate::gguf::ModelInfo;

pub const MIB: u64 = 1 << 20;
const PLE_OVERRIDE: &str = "per_layer_token_embd=CPU";
const ALL_EXPERTS_OVERRIDE: &str = r"\.ffn_.*_exps\.=CPU";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum DeviceKind {
    Local,
    Rpc { endpoint: String, node_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputeDevice {
    pub kind: DeviceKind,
    pub name: String,
    pub backend: String,
    /// Memory llama.cpp may use, after the safety reserve.
    pub usable_bytes: u64,
}

impl ComputeDevice {
    pub fn node_id(&self) -> Option<&str> {
        match &self.kind {
            DeviceKind::Rpc { node_id, .. } => Some(node_id),
            DeviceKind::Local => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanOptions {
    pub ctx: u32,
    pub cache_type: String,
    pub compute_reserve_bytes: u64,
    pub expert_placement: ExpertPlacement,
}

impl PlanOptions {
    pub fn from_config(config: &Config, ctx: u32) -> Self {
        Self {
            ctx,
            cache_type: config.cache_type.clone(),
            compute_reserve_bytes: config.compute_reserve_mb.saturating_mul(MIB),
            expert_placement: config.expert_placement,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceAllocation {
    pub device: ComputeDevice,
    /// Layers assigned by `--tensor-split` (the output layer counts as one).
    pub layers: u32,
    /// Estimated weights, KV cache and compute buffers on this device.
    pub estimated_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelPlan {
    pub model: ModelInfo,
    pub options: PlanOptions,
    /// Every device that was considered, whether or not it received layers.
    pub devices: Vec<ComputeDevice>,
    pub allocations: Vec<DeviceAllocation>,
    pub rpc: Vec<String>,
    pub tensor_split: Vec<u32>,
    pub ngl: u32,
    pub override_tensor: Option<String>,
    /// Force mmap so the engram table stays on NVMe even with RPC devices.
    pub mmap: bool,
    pub expert_layers_on_cpu: u32,
    pub fits: bool,
    pub warnings: Vec<String>,
}

impl ModelPlan {
    /// Arguments for `llama-server`, excluding host and port.
    pub fn llama_args(&self) -> Vec<String> {
        let mut a = vec!["-m".to_string(), self.model.path.display().to_string()];
        let mut push = |flag: &str, value: String| {
            a.push(flag.into());
            a.push(value);
        };
        if !self.rpc.is_empty() {
            push("--rpc", self.rpc.join(","));
        }
        if self.tensor_split.len() > 1 {
            let parts: Vec<String> = self.tensor_split.iter().map(u32::to_string).collect();
            push("--tensor-split", parts.join(","));
        }
        push("-ngl", self.ngl.to_string());
        if let Some(ot) = &self.override_tensor {
            push("-ot", ot.clone());
        }
        push("-c", self.options.ctx.to_string());
        if self.options.cache_type != "f16" {
            push("--cache-type-k", self.options.cache_type.clone());
            push("--cache-type-v", self.options.cache_type.clone());
        }
        a
    }

    /// Node ids of the remote peers this plan sends layers to.
    pub fn peer_ids(&self) -> BTreeSet<String> {
        self.allocations
            .iter()
            .filter_map(|a| a.device.node_id().map(str::to_string))
            .collect()
    }

    /// Recomputes the plan without `node_id`.
    pub fn rebalance_on_node_drop(&self, node_id: &str) -> ModelPlan {
        let devices = self
            .devices
            .iter()
            .filter(|d| d.node_id() != Some(node_id))
            .cloned()
            .collect();
        plan(self.model.clone(), devices, self.options.clone())
    }
}

fn cache_scale(cache_type: &str) -> (u64, u64) {
    // Fraction of the f16 KV size; block formats include per-block scales.
    match cache_type {
        "q8_0" => (17, 32),
        "q4_0" | "q4_1" => (9, 32),
        "f32" => (2, 1),
        _ => (1, 1),
    }
}

/// Estimated device bytes per layer: `(dense + KV, experts)`. The last entry is the output layer.
fn layer_costs(model: &ModelInfo, options: &PlanOptions) -> Vec<(u64, u64)> {
    let (num, den) = cache_scale(&options.cache_type);
    let kv = model
        .kv_bytes_per_token
        .saturating_mul(options.ctx.into())
        .saturating_mul(num)
        / den;
    let mut costs: Vec<(u64, u64)> = model
        .layers
        .iter()
        .enumerate()
        .map(|(i, l)| {
            let kv = if model.kv_layers.get(i).copied().unwrap_or(true) {
                kv
            } else {
                0
            };
            (l.dense + kv, l.experts)
        })
        .collect();
    costs.push((model.output_bytes, 0));
    costs
}

/// Splits `total` in proportion to `weights` (largest remainder).
fn proportional(total: usize, weights: &[u64]) -> Vec<usize> {
    let sum: u128 = weights.iter().map(|&w| u128::from(w)).sum();
    if sum == 0 {
        return vec![0; weights.len()];
    }
    let mut out: Vec<usize> = weights
        .iter()
        .map(|&w| (total as u128 * u128::from(w) / sum) as usize)
        .collect();
    let mut order: Vec<usize> = (0..weights.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(total as u128 * u128::from(weights[i]) % sum));
    let left = total - out.iter().sum::<usize>();
    for &i in order.iter().take(left) {
        out[i] += 1;
    }
    out
}

/// Assigns the trailing layers to devices in order without exceeding any budget.
/// Returns the per-device layer counts, or `None` if they do not all fit.
fn pack(costs: &[u64], budgets: &[u64]) -> Option<Vec<usize>> {
    // First-fit capacity of each device from the current position, then shrink
    // towards a proportional split so that no device is filled to the brim.
    let target = proportional(costs.len(), budgets);
    let mut counts = vec![0; budgets.len()];
    let mut next = 0;
    for (d, &budget) in budgets.iter().enumerate() {
        // Layers that later devices can absorb, filled from the back.
        let mut tail = costs.len();
        for &later in budgets[d + 1..].iter().rev() {
            let mut used = 0;
            while tail > next && used + costs[tail - 1] <= later {
                used += costs[tail - 1];
                tail -= 1;
            }
        }
        let needed = tail - next;
        let mut used = 0;
        while next < costs.len()
            && (counts[d] < target[d].max(needed))
            && used + costs[next] <= budget
        {
            used += costs[next];
            next += 1;
            counts[d] += 1;
        }
    }
    (next == costs.len()).then_some(counts)
}

/// `blk\.(3|4)\.ffn_.*_exps\.=CPU` for the given layers.
fn expert_override(layers: &[usize]) -> String {
    let list: Vec<String> = layers.iter().map(usize::to_string).collect();
    format!(r"blk\.({})\.ffn_.*_exps\.=CPU", list.join("|"))
}

/// Computes the flags for running `model` on `devices`.
///
/// Devices must be listed in any order; RPC peers are moved ahead of local ones.
pub fn plan(model: ModelInfo, mut devices: Vec<ComputeDevice>, options: PlanOptions) -> ModelPlan {
    devices.sort_by_key(|d| d.kind == DeviceKind::Local);
    let mut warnings = Vec::new();
    let budgets: Vec<u64> = devices
        .iter()
        .map(|d| d.usable_bytes.saturating_sub(options.compute_reserve_bytes))
        .collect();
    let capacity: u64 = budgets.iter().sum();

    let mut ple_overrides = Vec::new();
    if model.has_ple {
        ple_overrides.push(PLE_OVERRIDE.to_string());
    }

    let mut costs = layer_costs(&model, &options);
    if !model.parsed {
        warnings.push("model is not parseable GGUF; estimating from file size only".into());
    }
    let needed: u64 = costs.iter().map(|c| c.0 + c.1).sum();
    let size_known = model.parsed && !model.layers.is_empty();

    let mut experts_on_cpu: Vec<usize> = Vec::new();
    let mut counts = vec![0usize; devices.len()];
    let mut ngl = 0u32;
    let mut override_experts: Option<String> = None;
    let mut fits = false;

    if devices.is_empty() || capacity == 0 {
        warnings.push("no GPU memory available; running on CPU only".into());
        if model.expert_bytes() > 0 {
            override_experts = Some(ALL_EXPERTS_OVERRIDE.into());
        }
    } else if !size_known {
        counts = proportional(devices.len().max(100), &budgets);
        if model.total_bytes <= capacity {
            ngl = 999;
            fits = true;
        } else {
            warnings.push(
                "model exceeds device memory and its layer count is unknown; set -ngl by hand if llama.cpp runs out of memory".into(),
            );
            // Conservative guess for a typical 32-layer model.
            ngl = (32 * capacity / model.total_bytes.max(1)) as u32;
        }
    } else {
        let full: Vec<u64> = costs.iter().map(|c| c.0 + c.1).collect();
        if let Some(c) = pack(&full, &budgets) {
            counts = c;
            ngl = 999;
            fits = true;
        } else if model.expert_bytes() > 0 {
            let has_peers = devices.iter().any(|d| d.kind != DeviceKind::Local);
            let overflow = match options.expert_placement {
                ExpertPlacement::Auto => has_peers,
                ExpertPlacement::Cpu => false,
                ExpertPlacement::Overflow => true,
            };
            let dense: Vec<u64> = costs.iter().map(|c| c.0).collect();
            if let Some(c) = pack(&dense, &budgets) {
                counts = c;
                ngl = 999;
                fits = true;
                // Within each device's range, keep experts while room remains.
                let mut start = 0;
                for (d, &n) in counts.iter().enumerate() {
                    let range = start..start + n;
                    let mut spare = budgets[d] - dense[range.clone()].iter().sum::<u64>();
                    for i in range {
                        let experts = costs[i].1;
                        if experts == 0 {
                            continue;
                        }
                        if overflow && experts <= spare {
                            spare -= experts;
                        } else {
                            experts_on_cpu.push(i);
                        }
                    }
                    start += n;
                }
                let total_expert_layers = model.layers.iter().filter(|l| l.experts > 0).count();
                if experts_on_cpu.len() == total_expert_layers {
                    override_experts = Some(ALL_EXPERTS_OVERRIDE.into());
                } else if !experts_on_cpu.is_empty() {
                    override_experts = Some(expert_override(&experts_on_cpu));
                }
                for &i in &experts_on_cpu {
                    costs[i].1 = 0;
                }
                warnings.push(format!(
                    "device memory ({} MiB) is below the {} MiB needed; routed experts of {} layer(s) run on the CPU",
                    capacity / MIB,
                    needed / MIB,
                    experts_on_cpu.len()
                ));
                if has_peers && !overflow {
                    warnings.push("experts are pinned to CPU, so remote peers are unlikely to speed this model up".into());
                }
            } else {
                override_experts = Some(ALL_EXPERTS_OVERRIDE.into());
                experts_on_cpu = (0..model.layers.len())
                    .filter(|&i| model.layers[i].experts > 0)
                    .collect();
                for c in &mut costs {
                    c.1 = 0;
                }
            }
        }
        if !fits {
            // llama.cpp offloads the last `ngl` layers (plus output).
            let dense: Vec<u64> = costs.iter().map(|c| c.0 + c.1).collect();
            let mut start = 1;
            while start < dense.len() && pack(&dense[start..], &budgets).is_none() {
                start += 1;
            }
            if let Some(c) = pack(&dense[start..], &budgets) {
                counts = c;
                let offloaded: usize = counts.iter().sum();
                ngl = offloaded.saturating_sub(1) as u32;
            }
            warnings.push(format!(
                "only {ngl} of {} layers fit on the GPU(s)",
                model.layers.len()
            ));
        }
    }

    // Peers that received nothing only add latency, so they are left out.
    let first_layer = costs.len().saturating_sub(counts.iter().sum());
    let mut start = first_layer;
    let mut allocations = Vec::new();
    for (device, &n) in devices.iter().zip(&counts) {
        let estimated_bytes = if size_known && n > 0 {
            costs[start..start + n]
                .iter()
                .map(|c| c.0 + c.1)
                .sum::<u64>()
                + options.compute_reserve_bytes
        } else {
            0
        };
        start += if size_known { n } else { 0 };
        if n > 0 || device.kind == DeviceKind::Local {
            allocations.push(DeviceAllocation {
                device: device.clone(),
                layers: n as u32,
                estimated_bytes,
            });
        }
    }
    let rpc = allocations
        .iter()
        .filter_map(|a| match &a.device.kind {
            DeviceKind::Rpc { endpoint, .. } => Some(endpoint.clone()),
            DeviceKind::Local => None,
        })
        .collect();
    let tensor_split = allocations.iter().map(|a| a.layers).collect();

    let overrides: Vec<String> = ple_overrides.into_iter().chain(override_experts).collect();
    ModelPlan {
        mmap: model.has_ple,
        expert_layers_on_cpu: experts_on_cpu.len() as u32,
        override_tensor: (!overrides.is_empty()).then(|| overrides.join(",")),
        model,
        options,
        devices,
        allocations,
        rpc,
        tensor_split,
        ngl,
        fits,
        warnings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gguf::LayerBytes;

    fn model(layers: usize, dense_mb: u64, experts_mb: u64, ple: bool) -> ModelInfo {
        ModelInfo {
            path: "m-00001-of-00002.gguf".into(),
            parsed: true,
            layers: vec![
                LayerBytes {
                    dense: dense_mb * MIB,
                    experts: experts_mb * MIB
                };
                layers
            ],
            kv_layers: vec![true; layers],
            has_ple: ple,
            ple_bytes: if ple { 10_000 * MIB } else { 0 },
            ..Default::default()
        }
    }

    fn local(mb: u64) -> ComputeDevice {
        ComputeDevice {
            kind: DeviceKind::Local,
            name: "gpu".into(),
            backend: "cuda".into(),
            usable_bytes: mb * MIB,
        }
    }

    fn peer(id: &str, mb: u64) -> ComputeDevice {
        ComputeDevice {
            kind: DeviceKind::Rpc {
                endpoint: format!("{id}:50052"),
                node_id: id.into(),
            },
            name: id.into(),
            backend: "metal".into(),
            usable_bytes: mb * MIB,
        }
    }

    fn options() -> PlanOptions {
        PlanOptions {
            ctx: 4096,
            cache_type: "f16".into(),
            compute_reserve_bytes: 0,
            expert_placement: ExpertPlacement::Auto,
        }
    }

    #[test]
    fn proportional_split_sums_to_total() {
        assert_eq!(proportional(10, &[1, 1, 1]).iter().sum::<usize>(), 10);
        assert_eq!(proportional(30, &[2, 1]), vec![20, 10]);
        assert_eq!(proportional(3, &[0, 0]), vec![0, 0]);
    }

    #[test]
    fn pack_respects_budgets_in_order() {
        assert_eq!(pack(&[5, 5, 5, 5], &[10, 10]), Some(vec![2, 2]));
        assert_eq!(pack(&[5, 5, 5, 5], &[5, 100]), Some(vec![0, 4]));
        // The small device must take what the later one cannot.
        assert_eq!(pack(&[5, 5, 5, 5], &[5, 15]), Some(vec![1, 3]));
        assert_eq!(pack(&[9, 1, 1], &[2, 100]), Some(vec![0, 3]));
        assert_eq!(pack(&[5, 5, 5], &[9, 9]), None);
    }

    #[test]
    fn fitting_model_splits_proportionally_with_peers_first() {
        let p = plan(
            model(29, 100, 0, false),
            vec![local(8000), peer("mac", 16000)],
            options(),
        );
        assert!(p.fits);
        assert_eq!(p.ngl, 999);
        assert_eq!(p.rpc, vec!["mac:50052"]);
        assert_eq!(p.tensor_split, vec![20, 10]);
        assert_eq!(p.override_tensor, None);
        assert!(
            p.llama_args()
                .windows(2)
                .any(|w| w == ["--tensor-split", "20,10"])
        );
    }

    #[test]
    fn ple_model_without_peers_keeps_experts_and_engram_on_cpu() {
        let p = plan(model(40, 50, 400, true), vec![local(6000)], options());
        assert_eq!(
            p.override_tensor.as_deref(),
            Some(r"per_layer_token_embd=CPU,\.ffn_.*_exps\.=CPU")
        );
        assert!(p.fits && p.mmap);
        assert_eq!((p.ngl, p.expert_layers_on_cpu), (999, 40));
        assert!(p.rpc.is_empty());
    }

    #[test]
    fn engram_stays_on_cpu_even_when_everything_else_fits() {
        let p = plan(model(10, 50, 100, true), vec![local(64_000)], options());
        assert_eq!(
            p.override_tensor.as_deref(),
            Some("per_layer_token_embd=CPU")
        );
    }

    #[test]
    fn peers_keep_as_many_experts_as_they_hold() {
        let p = plan(
            model(20, 100, 500, false),
            vec![local(4000), peer("mac", 4000)],
            options(),
        );
        // An 11/10 layer split leaves room for 5 and 6 expert layers.
        assert_eq!(p.expert_layers_on_cpu, 9);
        assert!(p.override_tensor.as_deref().unwrap().starts_with(r"blk\.("));
        for a in &p.allocations {
            assert!(a.estimated_bytes <= a.device.usable_bytes, "{a:?}");
        }
    }

    #[test]
    fn dense_model_too_large_offloads_partially() {
        let p = plan(model(40, 1000, 0, false), vec![local(8000)], options());
        assert!(!p.fits);
        assert_eq!(p.ngl, 8);
        assert!(p.allocations[0].estimated_bytes <= 8000 * MIB);
    }

    #[test]
    fn no_gpu_means_zero_layers() {
        let p = plan(model(10, 10, 10, true), vec![], options());
        assert_eq!(p.ngl, 0);
        assert!(
            p.override_tensor
                .unwrap()
                .starts_with("per_layer_token_embd=CPU")
        );
    }

    #[test]
    fn kv_cache_counts_against_capacity() {
        let mut m = model(10, 100, 0, false);
        m.kv_bytes_per_token = 25_600; // 100 MiB per layer at 4096 tokens
        assert!(!plan(m.clone(), vec![local(1500)], options()).fits);
        let q = PlanOptions {
            cache_type: "q4_0".into(),
            ..options()
        };
        assert!(plan(m, vec![local(1500)], q).fits);
    }

    #[test]
    fn dropping_a_node_rebalances_onto_the_rest() {
        let before = plan(
            model(30, 400, 0, false),
            vec![local(8000), peer("a", 8000), peer("b", 8000)],
            options(),
        );
        assert!(before.fits);
        assert_eq!(before.peer_ids().len(), 2);
        let after = before.rebalance_on_node_drop("a");
        assert_eq!(after.rpc, vec!["b:50052"]);
        assert!(after.fits);
        assert_eq!(after.tensor_split.iter().sum::<u32>(), 31);
        let alone = after.rebalance_on_node_drop("b");
        assert!(alone.rpc.is_empty() && !alone.fits);
        assert_eq!(alone.tensor_split.len(), 1);
    }
}
