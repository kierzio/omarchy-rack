//! Minimal GGUF reader: split-shard discovery, metadata and tensor byte sizes.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, Read, Seek};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

const MAX_STRING: u64 = 64 << 20;
const MAX_COUNT: u64 = 16 << 20;

/// Per-layer weight sizes, split into routed experts and everything else.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LayerBytes {
    pub dense: u64,
    pub experts: u64,
}

/// What the planner needs to know about a model.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelInfo {
    /// First shard: the path to hand to llama.cpp.
    pub path: PathBuf,
    pub shards: Vec<PathBuf>,
    pub total_bytes: u64,
    /// False when the file is not parseable GGUF and only its size is known.
    pub parsed: bool,
    pub arch: Option<String>,
    pub name: Option<String>,
    pub layers: Vec<LayerBytes>,
    /// Which layers hold an attention KV cache (hybrid models skip recurrent ones).
    pub kv_layers: Vec<bool>,
    /// Per-layer n-gram engram table, served from NVMe through mmap.
    pub ple_bytes: u64,
    pub has_ple: bool,
    pub token_embd_bytes: u64,
    pub output_bytes: u64,
    /// KV bytes per token per attention layer at f16.
    pub kv_bytes_per_token: u64,
}

impl ModelInfo {
    pub fn expert_bytes(&self) -> u64 {
        self.layers.iter().map(|l| l.experts).sum()
    }

    pub fn dense_bytes(&self) -> u64 {
        self.layers.iter().map(|l| l.dense).sum()
    }
}

/// Splits `name-00001-of-00002.gguf` into `(name, index, total)`.
pub fn parse_split_name(file_name: &str) -> Option<(&str, u32, u32)> {
    let stem = file_name.strip_suffix(".gguf")?;
    let (rest, total) = stem.rsplit_once("-of-")?;
    let (prefix, index) = rest.rsplit_once('-')?;
    let digits = |s: &str| s.len() == 5 && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(total) || !digits(index) {
        return None;
    }
    let (index, total) = (index.parse().ok()?, total.parse().ok()?);
    (index >= 1 && index <= total).then_some((prefix, index, total))
}

/// All shards of a model in order, given any one of them.
pub fn discover_shards(path: &Path) -> Result<Vec<PathBuf>> {
    if !path.is_file() {
        bail!("model file not found: {}", path.display());
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let Some((prefix, _, total)) = parse_split_name(name) else {
        return Ok(vec![path.to_path_buf()]);
    };
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let shards: Vec<PathBuf> = (1..=total)
        .map(|i| dir.join(format!("{prefix}-{i:05}-of-{total:05}.gguf")))
        .collect();
    let missing: Vec<String> = shards
        .iter()
        .filter(|p| !p.is_file())
        .map(|p| p.display().to_string())
        .collect();
    if !missing.is_empty() {
        bail!("split model is incomplete, missing: {}", missing.join(", "));
    }
    Ok(shards)
}

#[derive(Debug, Clone)]
enum Value {
    Uint(u64),
    Str(String),
    Bools(Vec<bool>),
    Other,
}

struct Reader<R> {
    inner: R,
}

impl<R: Read> Reader<R> {
    fn bytes<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut b = [0; N];
        self.inner.read_exact(&mut b).context("truncated GGUF")?;
        Ok(b)
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.bytes()?))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.bytes()?))
    }
    fn count(&mut self) -> Result<u64> {
        let n = self.u64()?;
        if n > MAX_COUNT {
            bail!("implausible GGUF element count {n}");
        }
        Ok(n)
    }
    fn string(&mut self) -> Result<String> {
        let n = self.u64()?;
        if n > MAX_STRING {
            bail!("implausible GGUF string length {n}");
        }
        let mut b = vec![0; n as usize];
        self.inner.read_exact(&mut b).context("truncated GGUF")?;
        Ok(String::from_utf8_lossy(&b).into_owned())
    }

    fn value(&mut self, ty: u32) -> Result<Value> {
        Ok(match ty {
            0 => Value::Uint(self.bytes::<1>()?[0].into()),
            2 => Value::Uint(u16::from_le_bytes(self.bytes()?).into()),
            4 => Value::Uint(self.u32()?.into()),
            10 => Value::Uint(self.u64()?),
            5 => Value::Uint(i32::from_le_bytes(self.bytes()?).max(0) as u64),
            11 => Value::Uint(i64::from_le_bytes(self.bytes()?).max(0) as u64),
            1 | 7 => {
                self.bytes::<1>()?;
                Value::Other
            }
            3 => {
                self.bytes::<2>()?;
                Value::Other
            }
            6 => {
                self.bytes::<4>()?;
                Value::Other
            }
            12 => {
                self.bytes::<8>()?;
                Value::Other
            }
            8 => Value::Str(self.string()?),
            9 => {
                let element = self.u32()?;
                if element == 9 {
                    bail!("nested GGUF arrays are not supported");
                }
                let n = self.count()?;
                if element == 7 {
                    let mut out = Vec::new();
                    for _ in 0..n {
                        out.push(self.bytes::<1>()?[0] != 0);
                    }
                    Value::Bools(out)
                } else {
                    for _ in 0..n {
                        self.value(element)?;
                    }
                    Value::Other
                }
            }
            other => bail!("unknown GGUF value type {other}"),
        })
    }
}

struct Shard {
    meta: BTreeMap<String, Value>,
    /// `(tensor name, bytes)`
    tensors: Vec<(String, u64)>,
}

fn read_shard(path: &Path) -> Result<Shard> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let file_len = file.metadata()?.len();
    let mut r = Reader {
        inner: BufReader::with_capacity(1 << 20, file),
    };
    if &r.bytes::<4>()? != b"GGUF" {
        bail!("{} is not a GGUF file", path.display());
    }
    let version = r.u32()?;
    if !(2..=3).contains(&version) {
        bail!("unsupported GGUF version {version}");
    }
    let n_tensors = r.count()?;
    let n_kv = r.count()?;
    let mut meta = BTreeMap::new();
    for _ in 0..n_kv {
        let key = r.string()?;
        let ty = r.u32()?;
        let value = r.value(ty)?;
        if !key.starts_with("tokenizer.") {
            meta.insert(key, value);
        }
    }
    let mut offsets = Vec::new();
    for _ in 0..n_tensors {
        let name = r.string()?;
        let dims = r.u32()?;
        if dims > 8 {
            bail!("tensor {name} has {dims} dimensions");
        }
        for _ in 0..dims {
            r.u64()?;
        }
        r.u32()?; // ggml type
        offsets.push((r.u64()?, name));
    }
    let align = match meta.get("general.alignment") {
        Some(Value::Uint(a)) if *a > 0 => *a,
        _ => 32,
    };
    let data_start = r.inner.stream_position()?.next_multiple_of(align);
    let data_len = file_len.saturating_sub(data_start);
    // Sizes come from offset gaps, which works for every ggml quantization type.
    offsets.sort_unstable();
    let ends: Vec<u64> = offsets
        .iter()
        .skip(1)
        .map(|(o, _)| *o)
        .chain([data_len])
        .collect();
    let mut tensors = Vec::with_capacity(offsets.len());
    for ((offset, name), end) in offsets.into_iter().zip(ends) {
        if end < offset || end > data_len {
            bail!("{} is truncated at tensor {name}", path.display());
        }
        tensors.push((name, end - offset));
    }
    Ok(Shard { meta, tensors })
}

/// Reads a model (all shards). Non-GGUF files fall back to size only.
pub fn inspect(path: &Path) -> Result<ModelInfo> {
    let shards = discover_shards(path)?;
    let mut info = ModelInfo {
        path: shards[0].clone(),
        ..Default::default()
    };
    for s in &shards {
        info.total_bytes += s.metadata()?.len();
    }
    let mut magic = [0; 4];
    let is_gguf = File::open(&shards[0])?.read_exact(&mut magic).is_ok() && &magic == b"GGUF";
    info.shards = shards;
    if !is_gguf {
        return Ok(info);
    }

    let mut meta = BTreeMap::new();
    let mut layers: BTreeMap<usize, LayerBytes> = BTreeMap::new();
    for (i, path) in info.shards.iter().enumerate() {
        let shard = read_shard(path)?;
        if i == 0 {
            meta = shard.meta;
        }
        for (name, bytes) in shard.tensors {
            if let Some(rest) = name.strip_prefix("blk.") {
                let (index, tensor) = rest.split_once('.').context("malformed blk tensor")?;
                let index: usize = index.parse().context("malformed layer index")?;
                if index > 4096 {
                    bail!("implausible layer index {index}");
                }
                let layer = layers.entry(index).or_default();
                if tensor.starts_with("ffn_") && tensor.contains("_exps.") {
                    layer.experts += bytes;
                } else {
                    layer.dense += bytes;
                }
            } else if name.starts_with("per_layer_token_embd") {
                info.ple_bytes += bytes;
            } else if name.starts_with("token_embd") {
                info.token_embd_bytes += bytes;
            } else {
                info.output_bytes += bytes;
            }
        }
    }

    let string = |k: &str| match meta.get(k) {
        Some(Value::Str(s)) => Some(s.clone()),
        _ => None,
    };
    info.parsed = true;
    info.arch = string("general.architecture");
    info.name = string("general.name");
    let arch = info.arch.clone().unwrap_or_default();
    let uint = |k: &str| match meta.get(&format!("{arch}.{k}")) {
        Some(Value::Uint(v)) => Some(*v),
        _ => None,
    };
    info.has_ple = info.ple_bytes > 0
        || uint("ple.ngram_size").is_some()
        || uint("embedding_length_per_layer_input").is_some();

    let n = layers.keys().next_back().map_or(0, |i| i + 1);
    info.layers = (0..n)
        .map(|i| layers.remove(&i).unwrap_or_default())
        .collect();
    info.kv_layers = match meta.get(&format!("{arch}.attention.recurrent_layers")) {
        Some(Value::Bools(r)) => (0..n)
            .map(|i| !r.get(i).copied().unwrap_or(false))
            .collect(),
        _ => vec![true; n],
    };

    let embd = uint("embedding_length").unwrap_or(0);
    let heads = uint("attention.head_count").unwrap_or(1).max(1);
    let kv_heads = uint("attention.head_count_kv").unwrap_or(heads);
    let head_dim = embd / heads;
    let key = uint("attention.key_length").unwrap_or(head_dim);
    let value = uint("attention.value_length").unwrap_or(head_dim);
    info.kv_bytes_per_token = kv_heads
        .saturating_mul(key.saturating_add(value))
        .saturating_mul(2);
    Ok(info)
}

/// Writes small synthetic GGUF files for tests.
pub mod fixture {
    use std::io::Write;
    use std::path::Path;

    pub enum Meta<'a> {
        U32(u32),
        Str(&'a str),
        Bools(&'a [bool]),
    }

    fn string(out: &mut Vec<u8>, s: &str) {
        out.extend((s.len() as u64).to_le_bytes());
        out.extend(s.as_bytes());
    }

    /// Tensor sizes must be multiples of 32. Data is left sparse.
    pub fn write(
        path: &Path,
        meta: &[(&str, Meta)],
        tensors: &[(&str, u64)],
    ) -> std::io::Result<()> {
        let mut out = b"GGUF".to_vec();
        out.extend(3u32.to_le_bytes());
        out.extend((tensors.len() as u64).to_le_bytes());
        out.extend((meta.len() as u64).to_le_bytes());
        for (key, value) in meta {
            string(&mut out, key);
            match value {
                Meta::U32(v) => {
                    out.extend(4u32.to_le_bytes());
                    out.extend(v.to_le_bytes());
                }
                Meta::Str(s) => {
                    out.extend(8u32.to_le_bytes());
                    string(&mut out, s);
                }
                Meta::Bools(b) => {
                    out.extend(9u32.to_le_bytes());
                    out.extend(7u32.to_le_bytes());
                    out.extend((b.len() as u64).to_le_bytes());
                    out.extend(b.iter().map(|&x| u8::from(x)));
                }
            }
        }
        let mut offset = 0u64;
        for (name, size) in tensors {
            string(&mut out, name);
            out.extend(1u32.to_le_bytes());
            out.extend((size / 4).to_le_bytes());
            out.extend(0u32.to_le_bytes());
            out.extend(offset.to_le_bytes());
            offset += size;
        }
        let data_start = (out.len() as u64).next_multiple_of(32);
        let mut f = std::fs::File::create(path)?;
        f.write_all(&out)?;
        f.set_len(data_start + offset)
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::{Meta, write};
    use super::*;

    #[test]
    fn split_names() {
        assert_eq!(
            parse_split_name("m-Q4-00001-of-00002.gguf"),
            Some(("m-Q4", 1, 2))
        );
        assert_eq!(parse_split_name("m.gguf"), None);
        assert_eq!(parse_split_name("m-00003-of-00002.gguf"), None);
        assert_eq!(parse_split_name("m-1-of-2.gguf"), None);
    }

    #[test]
    fn finds_siblings_from_any_shard_and_reports_missing() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("m-00001-of-00002.gguf");
        let second = dir.path().join("m-00002-of-00002.gguf");
        std::fs::write(&second, b"x").unwrap();
        let err = discover_shards(&second).unwrap_err().to_string();
        assert!(err.contains("m-00001-of-00002.gguf"), "{err}");
        std::fs::write(&first, b"yy").unwrap();
        assert_eq!(
            discover_shards(&second).unwrap(),
            vec![first.clone(), second]
        );
        let info = inspect(&first).unwrap();
        assert!(!info.parsed);
        assert_eq!(info.total_bytes, 3);
    }

    #[test]
    fn categorises_tensors_across_shards() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("m-00001-of-00002.gguf");
        write(
            &first,
            &[
                ("general.architecture", Meta::Str("q")),
                ("q.embedding_length", Meta::U32(64)),
                ("q.attention.head_count", Meta::U32(4)),
                ("q.attention.recurrent_layers", Meta::Bools(&[true, false])),
                ("q.ple.ngram_size", Meta::U32(3)),
            ],
            &[
                ("token_embd.weight", 64),
                ("blk.0.attn_q.weight", 96),
                ("blk.0.ffn_up_exps.weight", 320),
                ("blk.1.ffn_up_shexp.weight", 128),
                ("output.weight", 32),
            ],
        )
        .unwrap();
        write(
            &dir.path().join("m-00002-of-00002.gguf"),
            &[],
            &[("per_layer_token_embd.weight", 640)],
        )
        .unwrap();
        let info = inspect(&first).unwrap();
        assert!(info.parsed && info.has_ple);
        assert_eq!(info.ple_bytes, 640);
        assert_eq!(
            info.layers,
            vec![
                LayerBytes {
                    dense: 96,
                    experts: 320
                },
                LayerBytes {
                    dense: 128,
                    experts: 0
                }
            ]
        );
        assert_eq!(info.kv_layers, vec![false, true]);
        assert_eq!(info.kv_bytes_per_token, 4 * 32 * 2);
        assert_eq!((info.token_embd_bytes, info.output_bytes), (64, 32));
    }

    #[test]
    fn truncated_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.gguf");
        write(&p, &[], &[("a", 320), ("b", 320)]).unwrap();
        let len = p.metadata().unwrap().len();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&p)
            .unwrap()
            .set_len(len - 400)
            .unwrap();
        assert!(inspect(&p).is_err());
    }
}
