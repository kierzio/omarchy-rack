//! Neural 4-stem separation through ONNX Runtime, loaded at run time.
//!
//! Only the small part of the ONNX Runtime C API needed here is bound. The
//! `OrtApi` struct is an append-only table of function pointers, so the indices
//! below are stable across releases.

use std::ffi::{c_char, c_void, CStr, CString, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use anyhow::{anyhow, bail, ensure, Context, Result};
use libloading::Library;
use rustfft::{num_complex::Complex32, FftPlanner};
use stemwire_ladspa::{BASS, DRUMS, OTHER, STEMS, VOCALS};

pub const DEFAULT_RUNTIME: &str = "/opt/superwhisper/lib/libonnxruntime.so";
/// Sample rate Demucs and MDX weights are trained at.
pub const MODEL_RATE: u32 = 44_100;
/// Oldest C API revision providing everything used here.
const API_VERSION: u32 = 17;
const FLOAT: i32 = 1;

/// Indices into `OrtApi`.
mod api {
    pub const GET_ERROR_MESSAGE: usize = 2;
    pub const CREATE_ENV: usize = 3;
    pub const CREATE_SESSION: usize = 7;
    pub const RUN: usize = 9;
    pub const CREATE_SESSION_OPTIONS: usize = 10;
    pub const SET_GRAPH_OPTIMIZATION: usize = 23;
    pub const SET_INTRA_THREADS: usize = 24;
    pub const INPUT_COUNT: usize = 30;
    pub const OUTPUT_COUNT: usize = 31;
    pub const INPUT_TYPE_INFO: usize = 33;
    pub const OUTPUT_TYPE_INFO: usize = 34;
    pub const INPUT_NAME: usize = 36;
    pub const OUTPUT_NAME: usize = 37;
    pub const CREATE_TENSOR: usize = 49;
    pub const TENSOR_DATA: usize = 51;
    pub const CAST_TO_TENSOR_INFO: usize = 55;
    pub const ELEMENT_TYPE: usize = 60;
    pub const DIMENSION_COUNT: usize = 61;
    pub const DIMENSIONS: usize = 62;
    pub const TYPE_AND_SHAPE: usize = 65;
    pub const CREATE_CPU_MEMORY_INFO: usize = 69;
    pub const ALLOCATOR_FREE: usize = 76;
    pub const DEFAULT_ALLOCATOR: usize = 78;
    pub const RELEASE_ENV: usize = 92;
    pub const RELEASE_STATUS: usize = 93;
    pub const RELEASE_MEMORY_INFO: usize = 94;
    pub const RELEASE_SESSION: usize = 95;
    pub const RELEASE_VALUE: usize = 96;
    pub const RELEASE_TYPE_INFO: usize = 98;
    pub const RELEASE_SHAPE_INFO: usize = 99;
    pub const RELEASE_SESSION_OPTIONS: usize = 100;
}

type Ptr = *mut c_void;
type Status = *mut c_void;
type Release = unsafe extern "system" fn(Ptr);

#[repr(C)]
struct ApiBase {
    get_api: unsafe extern "system" fn(u32) -> *const usize,
    get_version_string: unsafe extern "system" fn() -> *const c_char,
}

/// A loaded ONNX Runtime library.
pub struct Runtime {
    table: *const usize,
    pub version: String,
    pub path: PathBuf,
    _library: Library,
}

pub fn runtime_path() -> PathBuf {
    std::env::var_os("ORT_DYLIB_PATH")
        .filter(|p| !OsStr::is_empty(p))
        .map(PathBuf::from)
        .unwrap_or_else(|| DEFAULT_RUNTIME.into())
}

/// Fetch entry `$index` of the API table as a function of type `$ty`.
macro_rules! ort {
    ($rt:expr, $index:expr, $ty:ty) => {{
        // SAFETY: `$index` names a function of exactly this signature.
        #[allow(unused_unsafe)] // expands inside callers' `unsafe` blocks too
        let f: $ty = unsafe { std::mem::transmute::<usize, $ty>(*$rt.table.add($index)) };
        f
    }};
}

impl Runtime {
    pub fn load(path: &Path) -> Result<Self> {
        // SAFETY: loading ONNX Runtime runs its initialisers; the path is user configuration.
        let library = unsafe { Library::new(path) }
            .with_context(|| format!("cannot load ONNX Runtime from {}", path.display()))?;
        // SAFETY: signature from the ONNX Runtime C API.
        let (table, version) = unsafe {
            let get_base: libloading::Symbol<unsafe extern "system" fn() -> *const ApiBase> =
                library
                    .get(b"OrtGetApiBase\0")
                    .context("not an ONNX Runtime library")?;
            let base = get_base();
            ensure!(!base.is_null(), "OrtGetApiBase returned null");
            let version = CStr::from_ptr(((*base).get_version_string)())
                .to_string_lossy()
                .into_owned();
            (((*base).get_api)(API_VERSION), version)
        };
        ensure!(
            !table.is_null(),
            "ONNX Runtime {version} is too old (need API {API_VERSION})"
        );
        Ok(Self {
            table,
            version,
            path: path.to_owned(),
            _library: library,
        })
    }

    fn check(&self, status: Status) -> Result<()> {
        if status.is_null() {
            return Ok(());
        }
        let message = ort!(
            self,
            api::GET_ERROR_MESSAGE,
            unsafe extern "system" fn(Status) -> *const c_char
        );
        // SAFETY: `status` is a live OrtStatus, released after its message is copied.
        let text = unsafe {
            CStr::from_ptr(message(status))
                .to_string_lossy()
                .into_owned()
        };
        unsafe { ort!(self, api::RELEASE_STATUS, Release)(status) };
        Err(anyhow!("ONNX Runtime: {text}"))
    }
}

/// An owned ONNX Runtime object, released on drop.
struct Owned<'a> {
    ptr: Ptr,
    release: usize,
    rt: &'a Runtime,
}

impl Drop for Owned<'_> {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: `release` is the matching Release* entry for `ptr`.
            unsafe { ort!(self.rt, self.release, Release)(self.ptr) };
        }
    }
}

#[derive(Debug, Clone)]
pub struct IoInfo {
    pub name: CString,
    /// Negative entries are dynamic.
    pub shape: Vec<i64>,
    pub element_type: i32,
}

pub struct Session<'a> {
    // Field order matters: the session must be released before its environment.
    session: Owned<'a>,
    _env: Owned<'a>,
    rt: &'a Runtime,
    pub inputs: Vec<IoInfo>,
    pub outputs: Vec<IoInfo>,
}

impl<'a> Session<'a> {
    pub fn open(rt: &'a Runtime, model: &Path) -> Result<Self> {
        type CreateEnv = unsafe extern "system" fn(i32, *const c_char, *mut Ptr) -> Status;
        type CreateOptions = unsafe extern "system" fn(*mut Ptr) -> Status;
        type SetInt = unsafe extern "system" fn(Ptr, i32) -> Status;
        type CreateSession = unsafe extern "system" fn(Ptr, *const c_char, Ptr, *mut Ptr) -> Status;

        let owned = |ptr, release| Owned { ptr, release, rt };
        let path = CString::new(model.as_os_str().as_bytes()).context("model path contains NUL")?;
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(8)) as i32;

        let mut env = null_mut();
        // SAFETY (all blocks below): arguments follow the C API contract.
        rt.check(unsafe {
            ort!(rt, api::CREATE_ENV, CreateEnv)(
                3, /* errors only */
                c"stemwire".as_ptr(),
                &mut env,
            )
        })?;
        let env = owned(env, api::RELEASE_ENV);

        let mut options = null_mut();
        rt.check(unsafe { ort!(rt, api::CREATE_SESSION_OPTIONS, CreateOptions)(&mut options) })?;
        let options = owned(options, api::RELEASE_SESSION_OPTIONS);
        rt.check(unsafe { ort!(rt, api::SET_INTRA_THREADS, SetInt)(options.ptr, threads) })?;
        rt.check(unsafe { ort!(rt, api::SET_GRAPH_OPTIMIZATION, SetInt)(options.ptr, 99) })?;

        let mut session = null_mut();
        rt.check(unsafe {
            ort!(rt, api::CREATE_SESSION, CreateSession)(
                env.ptr,
                path.as_ptr(),
                options.ptr,
                &mut session,
            )
        })
        .with_context(|| format!("cannot load model {}", model.display()))?;
        let session = owned(session, api::RELEASE_SESSION);

        let inputs = Self::describe(
            rt,
            session.ptr,
            api::INPUT_COUNT,
            api::INPUT_NAME,
            api::INPUT_TYPE_INFO,
        )?;
        let outputs = Self::describe(
            rt,
            session.ptr,
            api::OUTPUT_COUNT,
            api::OUTPUT_NAME,
            api::OUTPUT_TYPE_INFO,
        )?;
        Ok(Self {
            session,
            _env: env,
            rt,
            inputs,
            outputs,
        })
    }

    fn describe(
        rt: &Runtime,
        session: Ptr,
        count: usize,
        name: usize,
        info: usize,
    ) -> Result<Vec<IoInfo>> {
        type Count = unsafe extern "system" fn(Ptr, *mut usize) -> Status;
        type Name = unsafe extern "system" fn(Ptr, usize, Ptr, *mut *mut c_char) -> Status;
        type TypeInfo = unsafe extern "system" fn(Ptr, usize, *mut Ptr) -> Status;
        type Cast = unsafe extern "system" fn(Ptr, *mut Ptr) -> Status;
        type GetAllocator = unsafe extern "system" fn(*mut Ptr) -> Status;
        type Free = unsafe extern "system" fn(Ptr, Ptr) -> Status;

        let mut allocator = null_mut();
        // SAFETY (all blocks below): arguments follow the C API contract.
        rt.check(unsafe { ort!(rt, api::DEFAULT_ALLOCATOR, GetAllocator)(&mut allocator) })?;
        let mut total = 0;
        rt.check(unsafe { ort!(rt, count, Count)(session, &mut total) })?;
        (0..total)
            .map(|i| {
                let mut raw = null_mut();
                rt.check(unsafe { ort!(rt, name, Name)(session, i, allocator, &mut raw) })?;
                let owned_name = unsafe { CStr::from_ptr(raw) }.to_owned();
                rt.check(unsafe { ort!(rt, api::ALLOCATOR_FREE, Free)(allocator, raw.cast()) })?;

                let mut ptr = null_mut();
                rt.check(unsafe { ort!(rt, info, TypeInfo)(session, i, &mut ptr) })?;
                let type_info = Owned {
                    ptr,
                    release: api::RELEASE_TYPE_INFO,
                    rt,
                };
                // Borrowed from `type_info`; null for non-tensor values.
                let mut tensor = null_mut();
                rt.check(unsafe {
                    ort!(rt, api::CAST_TO_TENSOR_INFO, Cast)(type_info.ptr, &mut tensor)
                })?;
                ensure!(
                    !tensor.is_null(),
                    "model input/output {owned_name:?} is not a tensor"
                );
                let (element_type, shape) = read_shape(rt, tensor)?;
                Ok(IoInfo {
                    name: owned_name,
                    shape,
                    element_type,
                })
            })
            .collect()
    }

    /// Run a single-input float model and return its first output.
    pub fn run(&self, data: &mut [f32], shape: &[i64]) -> Result<(Vec<i64>, Vec<f32>)> {
        type MemoryInfo = unsafe extern "system" fn(i32, i32, *mut Ptr) -> Status;
        type Tensor =
            unsafe extern "system" fn(Ptr, Ptr, usize, *const i64, usize, i32, *mut Ptr) -> Status;
        type Run = unsafe extern "system" fn(
            Ptr,
            Ptr,
            *const *const c_char,
            *const Ptr,
            usize,
            *const *const c_char,
            usize,
            *mut Ptr,
        ) -> Status;
        type Data = unsafe extern "system" fn(Ptr, *mut Ptr) -> Status;
        type Shape = unsafe extern "system" fn(Ptr, *mut Ptr) -> Status;

        let rt = self.rt;
        ensure!(
            shape.iter().product::<i64>() as usize == data.len(),
            "tensor shape mismatch"
        );
        let mut memory = null_mut();
        // SAFETY (all blocks below): `data` and `shape` outlive the input tensor.
        rt.check(unsafe { ort!(rt, api::CREATE_CPU_MEMORY_INFO, MemoryInfo)(1, 0, &mut memory) })?;
        let memory = Owned {
            ptr: memory,
            release: api::RELEASE_MEMORY_INFO,
            rt,
        };

        let mut input = null_mut();
        rt.check(unsafe {
            ort!(rt, api::CREATE_TENSOR, Tensor)(
                memory.ptr,
                data.as_mut_ptr().cast(),
                std::mem::size_of_val(data),
                shape.as_ptr(),
                shape.len(),
                FLOAT,
                &mut input,
            )
        })?;
        let input = Owned {
            ptr: input,
            release: api::RELEASE_VALUE,
            rt,
        };

        let input_name = [self.inputs[0].name.as_ptr()];
        let output_name = [self.outputs[0].name.as_ptr()];
        let inputs = [input.ptr];
        let mut output = null_mut();
        rt.check(unsafe {
            ort!(rt, api::RUN, Run)(
                self.session.ptr,
                null_mut(),
                input_name.as_ptr(),
                inputs.as_ptr(),
                1,
                output_name.as_ptr(),
                1,
                &mut output,
            )
        })?;
        let output = Owned {
            ptr: output,
            release: api::RELEASE_VALUE,
            rt,
        };

        let mut info = null_mut();
        rt.check(unsafe { ort!(rt, api::TYPE_AND_SHAPE, Shape)(output.ptr, &mut info) })?;
        let info = Owned {
            ptr: info,
            release: api::RELEASE_SHAPE_INFO,
            rt,
        };
        let (element_type, out_shape) = read_shape(rt, info.ptr)?;
        ensure!(element_type == FLOAT, "model output is not float32");
        let len = out_shape.iter().product::<i64>() as usize;
        let mut raw = null_mut();
        rt.check(unsafe { ort!(rt, api::TENSOR_DATA, Data)(output.ptr, &mut raw) })?;
        ensure!(!raw.is_null() || len == 0, "model returned no data");
        let values = unsafe { std::slice::from_raw_parts(raw.cast::<f32>(), len) }.to_vec();
        Ok((out_shape, values))
    }
}

fn read_shape(rt: &Runtime, info: Ptr) -> Result<(i32, Vec<i64>)> {
    type Element = unsafe extern "system" fn(*const c_void, *mut i32) -> Status;
    type Count = unsafe extern "system" fn(*const c_void, *mut usize) -> Status;
    type Dims = unsafe extern "system" fn(*const c_void, *mut i64, usize) -> Status;
    let (mut element, mut count) = (0, 0);
    // SAFETY: `info` is a live tensor type/shape info.
    rt.check(unsafe { ort!(rt, api::ELEMENT_TYPE, Element)(info, &mut element) })?;
    rt.check(unsafe { ort!(rt, api::DIMENSION_COUNT, Count)(info, &mut count) })?;
    let mut dims = vec![0i64; count];
    let out = if count == 0 {
        null::<i64>().cast_mut()
    } else {
        dims.as_mut_ptr()
    };
    rt.check(unsafe { ort!(rt, api::DIMENSIONS, Dims)(info, out, count) })?;
    Ok((element, dims))
}

/// Stereo buffer.
pub type Stereo = [Vec<f32>; 2];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelKind {
    /// Demucs style: `[1, 2, samples]` → `[1, sources, 2, samples]`.
    Waveform,
    /// MDX-Net style: `[1, 4, freq, frames]` spectrogram of one stem.
    Spectrogram,
}

pub fn model_kind(inputs: &[IoInfo], outputs: &[IoInfo]) -> Result<ModelKind> {
    ensure!(
        inputs.len() == 1 && !outputs.is_empty(),
        "expected a single-input model (hybrid exports that also want a spectrogram are not supported)"
    );
    ensure!(
        inputs[0].element_type == FLOAT && outputs[0].element_type == FLOAT,
        "only float32 models are supported"
    );
    match (inputs[0].shape.as_slice(), outputs[0].shape.len()) {
        (&[_, c, _], 4) if c == 2 || c < 0 => Ok(ModelKind::Waveform),
        (&[_, 4, f, t], 4) if f > 0 && t > 1 => Ok(ModelKind::Spectrogram),
        (shape, rank) => bail!("unsupported model layout: input {shape:?}, output rank {rank}"),
    }
}

/// Which stem a single-stem (MDX) model predicts, judged by its file name.
/// The flag is true for "instrumental" models, which predict everything but vocals.
pub fn stem_from_name(path: &Path) -> Option<(usize, bool)> {
    let name = path.file_stem()?.to_string_lossy().to_lowercase();
    if name.contains("inst") || name.contains("karaoke") {
        Some((VOCALS, true))
    } else if name.contains("voc") {
        Some((VOCALS, false))
    } else if name.contains("drum") {
        Some((DRUMS, false))
    } else if name.contains("bass") {
        Some((BASS, false))
    } else if name.contains("other") {
        Some((OTHER, false))
    } else {
        None
    }
}

/// Overlap-add `infer` over `audio` in `segment`-sized chunks with triangular weights.
fn chunked(
    audio: &Stereo,
    segment: usize,
    mut infer: impl FnMut(&Stereo) -> Result<Vec<Stereo>>,
) -> Result<Vec<Stereo>> {
    let len = audio[0].len();
    let step = (segment * 3 / 4).max(1);
    let mut sums: Vec<Stereo> = Vec::new();
    let mut weights = vec![0.0f32; len];
    let mut start = 0;
    while start < len {
        let take = segment.min(len - start);
        let chunk: Stereo = std::array::from_fn(|c| {
            let mut v = audio[c][start..start + take].to_vec();
            v.resize(segment, 0.0);
            v
        });
        let parts = infer(&chunk)?;
        if sums.is_empty() {
            sums = vec![std::array::from_fn(|_| vec![0.0; len]); parts.len()];
        }
        for i in 0..take {
            let w = (i + 1).min(segment - i) as f32;
            weights[start + i] += w;
            for (sum, part) in sums.iter_mut().zip(&parts) {
                sum[0][start + i] += w * part[0][i];
                sum[1][start + i] += w * part[1][i];
            }
        }
        if start + take == len {
            break;
        }
        start += step;
    }
    for sum in &mut sums {
        for ch in sum {
            for (v, w) in ch.iter_mut().zip(&weights) {
                *v /= w;
            }
        }
    }
    Ok(sums)
}

/// Demucs-style separation of 44.1 kHz audio into `[vocals, drums, bass, other]`.
pub fn run_waveform(session: &Session, audio: &Stereo) -> Result<[Stereo; STEMS]> {
    // htdemucs' training segment (7.8 s), used when the model length is dynamic.
    let segment = match session.inputs[0].shape[2] {
        n if n > 0 => n as usize,
        _ => 343_980,
    };
    // Demucs normalises the whole mix by the statistics of its mono downmix.
    let len = audio[0].len().max(1) as f64;
    let mono = || {
        audio[0]
            .iter()
            .zip(&audio[1])
            .map(|(l, r)| 0.5 * (*l as f64 + *r as f64))
    };
    let mean = mono().sum::<f64>() / len;
    let std = (mono().map(|v| (v - mean).powi(2)).sum::<f64>() / len)
        .sqrt()
        .max(1e-8);
    let (mean, std) = (mean as f32, std as f32);
    let normalised: Stereo =
        std::array::from_fn(|c| audio[c].iter().map(|v| (v - mean) / std).collect());

    let parts = chunked(&normalised, segment, |chunk| {
        let mut data = [chunk[0].as_slice(), chunk[1].as_slice()].concat();
        let (shape, out) = session.run(&mut data, &[1, 2, segment as i64])?;
        let &[1, sources, 2, samples] = shape.as_slice() else {
            bail!("unexpected model output shape {shape:?}");
        };
        ensure!(
            sources >= 4 && samples as usize == segment,
            "unexpected model output shape {shape:?}"
        );
        Ok(out
            .chunks_exact(2 * segment)
            .map(|s| [s[..segment].to_vec(), s[segment..].to_vec()])
            .collect())
    })?;

    let mut stems: [Stereo; STEMS] =
        std::array::from_fn(|_| std::array::from_fn(|_| vec![0.0; audio[0].len()]));
    // Demucs order is drums, bass, other, vocals; extra sources (guitar, piano) join "other".
    for (index, part) in parts.iter().enumerate() {
        let stem = [DRUMS, BASS, OTHER, VOCALS]
            .get(index)
            .copied()
            .unwrap_or(OTHER);
        for c in 0..2 {
            for (dst, src) in stems[stem][c].iter_mut().zip(&part[c]) {
                *dst += src * std + mean;
            }
        }
    }
    Ok(stems)
}

/// STFT size MDX-Net weights conventionally use for each stem.
pub fn default_mdx_fft(stem: usize) -> usize {
    [6144, 4096, 16384, 8192][stem]
}

/// MDX-Net separation of one stem from 44.1 kHz audio.
pub fn run_spectrogram(session: &Session, audio: &Stereo, n_fft: usize) -> Result<Stereo> {
    const HOP: usize = 1024;
    let shape = &session.inputs[0].shape;
    let (dim_f, frames) = (shape[2] as usize, shape[3] as usize);
    let bins = n_fft / 2 + 1;
    let chunk = HOP * (frames - 1);
    ensure!(
        dim_f <= bins,
        "model has {dim_f} frequency bins; --n-fft {n_fft} is too small"
    );
    ensure!(
        chunk > n_fft,
        "--n-fft {n_fft} is too large for a model with {frames} frames"
    );
    let trim = n_fft / 2;
    let step = chunk - 2 * trim;
    let len = audio[0].len();

    let mut planner = FftPlanner::new();
    let (forward, inverse) = (
        planner.plan_fft_forward(n_fft),
        planner.plan_fft_inverse(n_fft),
    );
    let window: Vec<f32> = (0..n_fft)
        .map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / n_fft as f32).cos())
        .collect();
    let mut norm = vec![0.0f32; chunk + 2 * trim];
    for t in 0..frames {
        for (i, w) in window.iter().enumerate() {
            norm[t * HOP + i] += w * w;
        }
    }

    let mut out: Stereo = std::array::from_fn(|_| vec![0.0; len]);
    let mut buf = vec![Complex32::default(); n_fft];
    for start in (0..len).step_by(step) {
        // Model input: [L real, L imag, R real, R imag] × dim_f × frames.
        let mut data = vec![0.0f32; 4 * dim_f * frames];
        for c in 0..2 {
            // `chunk` samples whose first and last `trim` are context, centre-padded.
            let mut signal = vec![0.0f32; chunk + 2 * trim];
            for i in 0..chunk {
                if let Some(j) = (start + i).checked_sub(trim).filter(|&j| j < len) {
                    signal[trim + i] = audio[c][j];
                }
            }
            for t in 0..frames {
                for i in 0..n_fft {
                    buf[i] = Complex32::new(signal[t * HOP + i] * window[i], 0.0);
                }
                forward.process(&mut buf);
                for f in 0..dim_f {
                    data[(2 * c * dim_f + f) * frames + t] = buf[f].re;
                    data[((2 * c + 1) * dim_f + f) * frames + t] = buf[f].im;
                }
            }
        }
        let (got_shape, spec) = session.run(&mut data, &[1, 4, dim_f as i64, frames as i64])?;
        ensure!(
            spec.len() == data.len(),
            "unexpected model output shape {got_shape:?}"
        );

        for c in 0..2 {
            let mut signal = vec![0.0f32; chunk + 2 * trim];
            for t in 0..frames {
                buf.fill(Complex32::default());
                for f in 0..dim_f {
                    let v = Complex32::new(
                        spec[(2 * c * dim_f + f) * frames + t],
                        spec[((2 * c + 1) * dim_f + f) * frames + t],
                    );
                    buf[f] = v;
                    if f > 0 && f < bins - 1 {
                        buf[n_fft - f] = v.conj();
                    }
                }
                inverse.process(&mut buf);
                for i in 0..n_fft {
                    signal[t * HOP + i] += buf[i].re / n_fft as f32 * window[i];
                }
            }
            for i in 0..step.min(len - start) {
                // Drop the STFT padding and the leading context.
                let at = 2 * trim + i;
                out[c][start + i] = signal[at] / norm[at].max(1e-8);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    // A minimal ONNX protobuf writer, enough to build tiny test models.
    fn varint(mut v: u64, out: &mut Vec<u8>) {
        while v >= 0x80 {
            out.push(v as u8 | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
    }
    fn int(field: u64, v: u64) -> Vec<u8> {
        let mut o = Vec::new();
        varint(field << 3, &mut o);
        varint(v, &mut o);
        o
    }
    fn bytes(field: u64, b: &[u8]) -> Vec<u8> {
        let mut o = Vec::new();
        varint(field << 3 | 2, &mut o);
        varint(b.len() as u64, &mut o);
        o.extend_from_slice(b);
        o
    }
    fn value_info(name: &str, dims: &[u64]) -> Vec<u8> {
        let shape: Vec<u8> = dims.iter().flat_map(|&d| bytes(1, &int(1, d))).collect();
        let tensor = [int(1, 1), bytes(2, &shape)].concat();
        [bytes(1, name.as_bytes()), bytes(2, &bytes(1, &tensor))].concat()
    }
    fn node(op: &str, inputs: &[&str], output: &str, attrs: &[Vec<u8>]) -> Vec<u8> {
        let mut o: Vec<u8> = inputs.iter().flat_map(|i| bytes(1, i.as_bytes())).collect();
        o.extend(bytes(2, output.as_bytes()));
        o.extend(bytes(4, op.as_bytes()));
        attrs.iter().for_each(|a| o.extend(bytes(5, a)));
        o
    }
    fn model(nodes: &[Vec<u8>], inits: &[Vec<u8>], input: Vec<u8>, output: Vec<u8>) -> Vec<u8> {
        let mut graph: Vec<u8> = nodes.iter().flat_map(|n| bytes(1, n)).collect();
        graph.extend(bytes(2, b"g"));
        inits.iter().for_each(|i| graph.extend(bytes(5, i)));
        graph.extend(bytes(11, &input));
        graph.extend(bytes(12, &output));
        let opset = [bytes(1, b""), int(2, 13)].concat();
        [int(1, 8), bytes(7, &graph), bytes(8, &opset)].concat()
    }

    /// Fake Demucs: source i = gain[i] × mix.
    fn fake_demucs(samples: u64, gains: [f32; 4]) -> Vec<u8> {
        let tensor = |name: &str, kind: u64, dims: &[u64], raw: &[u8]| {
            let mut o: Vec<u8> = dims.iter().flat_map(|&d| int(1, d)).collect();
            o.extend([int(2, kind), bytes(8, name.as_bytes()), bytes(9, raw)].concat());
            o
        };
        let axis_attr = [bytes(1, b"axis"), int(3, 1), int(20, 2)].concat();
        let mut nodes = vec![node("Unsqueeze", &["mix", "axes"], "u", &[])];
        let mut inits = vec![tensor("axes", 7, &[1], &1i64.to_le_bytes())];
        for (i, g) in gains.iter().enumerate() {
            inits.push(tensor(&format!("g{i}"), 1, &[1], &g.to_le_bytes()));
            nodes.push(node("Mul", &["u", &format!("g{i}")], &format!("s{i}"), &[]));
        }
        nodes.push(node(
            "Concat",
            &["s0", "s1", "s2", "s3"],
            "out",
            &[axis_attr],
        ));
        model(
            &nodes,
            &inits,
            value_info("mix", &[1, 2, samples]),
            value_info("out", &[1, 4, 2, samples]),
        )
    }

    fn fake_mdx(dim_f: u64, frames: u64) -> Vec<u8> {
        let dims = [1, 4, dim_f, frames];
        model(
            &[node("Identity", &["x"], "y", &[])],
            &[],
            value_info("x", &dims),
            value_info("y", &dims),
        )
    }

    fn runtime() -> Option<Runtime> {
        let path = runtime_path();
        if !path.exists() {
            eprintln!("skipping: no ONNX Runtime at {}", path.display());
            return None;
        }
        Some(Runtime::load(&path).unwrap())
    }

    fn write_model(name: &str, bytes: &[u8]) -> PathBuf {
        let p = std::env::temp_dir().join(format!("stemwire-{name}-{}.onnx", std::process::id()));
        std::fs::write(&p, bytes).unwrap();
        p
    }

    fn audio(len: usize) -> Stereo {
        [
            (0..len)
                .map(|i| 0.4 * (i as f32 * 0.031).sin() + 0.05)
                .collect(),
            (0..len).map(|i| 0.3 * (i as f32 * 0.047).sin()).collect(),
        ]
    }

    #[test]
    fn waveform_model_chunks_and_maps_stem_order() {
        let Some(rt) = runtime() else { return };
        let gains = [0.1, 0.2, 0.3, 0.4]; // drums, bass, other, vocals
        let path = write_model("demucs", &fake_demucs(1000, gains));
        let session = Session::open(&rt, &path).unwrap();
        assert_eq!(
            model_kind(&session.inputs, &session.outputs).unwrap(),
            ModelKind::Waveform
        );
        let mix = audio(3333);
        let stems = run_waveform(&session, &mix).unwrap();
        // The fake model is linear in the normalised signal: out = g·(x-mean)+mean.
        let mean = (0..mix[0].len())
            .map(|i| 0.5 * (mix[0][i] + mix[1][i]))
            .sum::<f32>()
            / 3333.0;
        for (stem, g) in [(DRUMS, 0.1), (BASS, 0.2), (OTHER, 0.3), (VOCALS, 0.4)] {
            for c in 0..2 {
                for i in 0..mix[c].len() {
                    let expect = g * (mix[c][i] - mean) + mean;
                    assert!(
                        (stems[stem][c][i] - expect).abs() < 1e-4,
                        "stem {stem} sample {i}"
                    );
                }
            }
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn identity_spectrogram_model_reconstructs_input() {
        let Some(rt) = runtime() else { return };
        let path = write_model("mdx-vocals", &fake_mdx(1025, 16));
        let session = Session::open(&rt, &path).unwrap();
        assert_eq!(
            model_kind(&session.inputs, &session.outputs).unwrap(),
            ModelKind::Spectrogram
        );
        let mix = audio(40_000);
        let out = run_spectrogram(&session, &mix, 2048).unwrap();
        for c in 0..2 {
            for i in 0..mix[c].len() {
                assert!(
                    (out[c][i] - mix[c][i]).abs() < 1e-3,
                    "sample {i}: {} vs {}",
                    out[c][i],
                    mix[c][i]
                );
            }
        }
        assert!(run_spectrogram(&session, &mix, 1024).is_err());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn bad_model_is_an_error() {
        let Some(rt) = runtime() else { return };
        let path = write_model("garbage", b"not an onnx model");
        assert!(Session::open(&rt, &path).is_err());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn stem_names() {
        assert_eq!(
            stem_from_name(Path::new("Kim_Vocal_2.onnx")),
            Some((VOCALS, false))
        );
        assert_eq!(
            stem_from_name(Path::new("UVR-MDX-NET-Inst_HQ_3.onnx")),
            Some((VOCALS, true))
        );
        assert_eq!(
            stem_from_name(Path::new("kuielab_b_drums.onnx")),
            Some((DRUMS, false))
        );
        assert_eq!(stem_from_name(Path::new("model.onnx")), None);
    }
}
