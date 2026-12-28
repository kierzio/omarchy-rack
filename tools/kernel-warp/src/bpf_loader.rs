//! Minimal safe wrapper over the parts of libbpf that kernel-warp needs.
//!
//! Nothing here attaches the scheduler except [`BpfObject::attach`]. Opening
//! and loading an object never changes which scheduler the kernel is running:
//! `struct_ops` maps declared in `.struct_ops.link` are only registered when a
//! link is created.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io;
use std::marker::PhantomData;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr::{self, NonNull};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Serialize;

use crate::topology::{CoreKind, Topology};

/// The scheduler object compiled by `build.rs`.
pub const EMBEDDED_OBJECT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/kernel_warp.bpf.o"));

// Keep these in sync with bpf/kernel_warp.bpf.c.
pub const MAX_CPUS: usize = 512;
pub const NR_CLASSES: usize = 3;
pub const NR_BUCKETS: usize = 24;
pub const COMM_LEN: usize = 16;
const EXIT_MSG_LEN: usize = 256;

pub const OPS_MAP: &str = "kernel_warp_ops";
pub const STATS_MAP: &str = "stats_map";
pub const HIST_MAP: &str = "lat_hist";
pub const CLASS_MAP: &str = "class_map";
pub const EXIT_MAP: &str = "exit_map";

pub const REQUIRED_PROGRAMS: [&str; 9] = [
    "kw_select_cpu",
    "kw_enqueue",
    "kw_dispatch",
    "kw_runnable",
    "kw_running",
    "kw_stopping",
    "kw_enable",
    "kw_init",
    "kw_exit",
];

#[allow(non_camel_case_types)]
mod ffi {
    use std::ffi::{c_char, c_int, c_void};

    macro_rules! opaque {
        ($($name:ident),*) => {$(
            #[repr(C)]
            pub struct $name { _private: [u8; 0] }
        )*};
    }
    opaque!(bpf_object, bpf_program, bpf_map, bpf_link, btf);

    /// Leading fields of `struct bpf_object_open_opts`; `sz` tells libbpf
    /// how much of the struct we provide.
    #[repr(C)]
    pub struct bpf_object_open_opts {
        pub sz: usize,
        pub object_name: *const c_char,
    }

    #[repr(C)]
    pub struct btf_type {
        pub name_off: u32,
        pub info: u32,
        pub size_or_type: u32,
    }

    #[repr(C)]
    pub struct btf_member {
        pub name_off: u32,
        pub type_: u32,
        pub offset: u32,
    }

    unsafe extern "C" {
        pub fn bpf_object__open_mem(
            buf: *const c_void,
            sz: usize,
            opts: *const bpf_object_open_opts,
        ) -> *mut bpf_object;
        pub fn bpf_object__load(obj: *mut bpf_object) -> c_int;
        pub fn bpf_object__close(obj: *mut bpf_object);
        pub fn bpf_object__btf(obj: *const bpf_object) -> *mut btf;
        pub fn bpf_object__next_program(
            obj: *const bpf_object,
            prog: *mut bpf_program,
        ) -> *mut bpf_program;
        pub fn bpf_object__next_map(obj: *const bpf_object, map: *const bpf_map) -> *mut bpf_map;

        pub fn bpf_program__name(prog: *const bpf_program) -> *const c_char;
        pub fn bpf_program__section_name(prog: *const bpf_program) -> *const c_char;
        pub fn bpf_program__insn_cnt(prog: *const bpf_program) -> usize;

        pub fn bpf_map__name(map: *const bpf_map) -> *const c_char;
        pub fn bpf_map__type(map: *const bpf_map) -> u32;
        pub fn bpf_map__key_size(map: *const bpf_map) -> u32;
        pub fn bpf_map__value_size(map: *const bpf_map) -> u32;
        pub fn bpf_map__max_entries(map: *const bpf_map) -> u32;
        pub fn bpf_map__fd(map: *const bpf_map) -> c_int;
        pub fn bpf_map__initial_value(map: *const bpf_map, psize: *mut usize) -> *mut c_void;
        pub fn bpf_map__attach_struct_ops(map: *const bpf_map) -> *mut bpf_link;
        pub fn bpf_link__destroy(link: *mut bpf_link) -> c_int;

        pub fn bpf_map_update_elem(
            fd: c_int,
            key: *const c_void,
            value: *const c_void,
            flags: u64,
        ) -> c_int;
        pub fn bpf_map_lookup_elem(fd: c_int, key: *const c_void, value: *mut c_void) -> c_int;
        pub fn bpf_obj_pin(fd: c_int, pathname: *const c_char) -> c_int;
        pub fn bpf_obj_get(pathname: *const c_char) -> c_int;
        pub fn libbpf_num_possible_cpus() -> c_int;

        pub fn btf__load_vmlinux_btf() -> *mut btf;
        pub fn btf__free(btf: *mut btf);
        pub fn btf__type_cnt(btf: *const btf) -> u32;
        pub fn btf__type_by_id(btf: *const btf, id: u32) -> *const btf_type;
        pub fn btf__name_by_offset(btf: *const btf, offset: u32) -> *const c_char;
        pub fn btf__find_by_name_kind(btf: *const btf, name: *const c_char, kind: u32) -> i32;
    }
}

const BTF_KIND_STRUCT: u32 = 4;
const BTF_KIND_FUNC: u32 = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Class {
    AudioRt = 0,
    Interactive = 1,
    Background = 2,
}

impl Class {
    pub const ALL: [Class; NR_CLASSES] = [Class::AudioRt, Class::Interactive, Class::Background];

    pub fn name(self) -> &'static str {
        match self {
            Class::AudioRt => "audio-rt",
            Class::Interactive => "interactive",
            Class::Background => "background",
        }
    }
}

/// Mirror of `struct kw_config`, placed in the object's `.rodata`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct KwConfig {
    pub slice_ns: [u64; NR_CLASSES],
    pub starve_ns: u64,
    pub nr_cpus: u32,
    pub nr_ecores: u32,
    pub strict_overflow: u32,
    pub preempt_interactive: u32,
    pub nr_online: u32,
    pub pad: u32,
    pub cpu_is_ecore: [u8; MAX_CPUS],
    pub smt_sibling: [i16; MAX_CPUS],
}

/// Scheduling knobs that differ between profiles.
#[derive(Debug, Clone, Copy)]
pub struct Tuning {
    pub slice_us: [u64; NR_CLASSES],
    pub starve_ms: u64,
    pub strict_overflow: bool,
    pub preempt_interactive: bool,
}

impl KwConfig {
    pub fn new(topology: &Topology, tuning: &Tuning) -> Result<Self> {
        let nr_cpus = topology.nr_cpu_ids();
        ensure!(
            nr_cpus <= MAX_CPUS,
            "{nr_cpus} CPU ids exceed the supported maximum of {MAX_CPUS}"
        );

        let mut cfg = Self {
            slice_ns: tuning.slice_us.map(|us| us * 1_000),
            starve_ns: tuning.starve_ms * 1_000_000,
            nr_cpus: nr_cpus as u32,
            nr_ecores: 0,
            strict_overflow: tuning.strict_overflow.into(),
            preempt_interactive: tuning.preempt_interactive.into(),
            nr_online: topology.cpus.len() as u32,
            pad: 0,
            cpu_is_ecore: [0; MAX_CPUS],
            smt_sibling: [-1; MAX_CPUS],
        };
        for cpu in &topology.cpus {
            if cpu.kind == CoreKind::Efficiency {
                cfg.cpu_is_ecore[cpu.id] = 1;
                cfg.nr_ecores += 1;
            }
            if let Some(&sibling) = cpu.thread_siblings.iter().find(|&&s| s != cpu.id)
                && sibling < MAX_CPUS
            {
                cfg.smt_sibling[cpu.id] = sibling as i16;
            }
        }
        Ok(cfg)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ProgramInfo {
    pub name: String,
    pub section: String,
    pub instructions: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct MapInfo {
    pub name: String,
    pub map_type: u32,
    pub key_size: u32,
    pub value_size: u32,
    pub max_entries: u32,
}

/// Result of checking the object's kernel dependencies against live BTF.
#[derive(Debug)]
pub struct BtfReport {
    pub kfuncs: Vec<String>,
    pub ops_members: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExitInfo {
    pub kind: u32,
    pub exit_code: i64,
    pub reason: String,
    pub message: String,
}

pub struct BpfObject {
    obj: NonNull<ffi::bpf_object>,
    /// ELF image borrowed by libbpf; `u64` storage keeps it aligned.
    _image: Vec<u64>,
    loaded: bool,
}

impl BpfObject {
    pub fn open(bytes: &[u8]) -> Result<Self> {
        ensure!(!bytes.is_empty(), "empty BPF object");
        let mut image = vec![0u64; bytes.len().div_ceil(8)];
        // SAFETY: the destination holds at least `bytes.len()` bytes.
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), image.as_mut_ptr().cast(), bytes.len());
        }

        let opts = ffi::bpf_object_open_opts {
            sz: size_of::<ffi::bpf_object_open_opts>(),
            object_name: c"kernel_warp".as_ptr(),
        };
        // SAFETY: `image` outlives the object; `opts` is valid for the call.
        let obj = unsafe { ffi::bpf_object__open_mem(image.as_ptr().cast(), bytes.len(), &opts) };
        let obj = NonNull::new(obj)
            .ok_or_else(|| anyhow!("bpf_object__open_mem: {}", io::Error::last_os_error()))?;
        Ok(Self {
            obj,
            _image: image,
            loaded: false,
        })
    }

    fn raw_maps(&self) -> impl Iterator<Item = NonNull<ffi::bpf_map>> + '_ {
        let mut prev: *const ffi::bpf_map = ptr::null();
        std::iter::from_fn(move || {
            // SAFETY: `obj` is valid and `prev` came from this object.
            let next = unsafe { ffi::bpf_object__next_map(self.obj.as_ptr(), prev) };
            prev = next;
            NonNull::new(next)
        })
    }

    pub fn programs(&self) -> Vec<ProgramInfo> {
        let mut out = Vec::new();
        let mut prog = ptr::null_mut();
        loop {
            // SAFETY: `obj` is valid and `prog` came from this object.
            prog = unsafe { ffi::bpf_object__next_program(self.obj.as_ptr(), prog) };
            if prog.is_null() {
                return out;
            }
            // SAFETY: `prog` is non-null and names are NUL-terminated.
            unsafe {
                out.push(ProgramInfo {
                    name: cstr(ffi::bpf_program__name(prog)),
                    section: cstr(ffi::bpf_program__section_name(prog)),
                    instructions: ffi::bpf_program__insn_cnt(prog),
                });
            }
        }
    }

    pub fn maps(&self) -> Vec<MapInfo> {
        self.raw_maps()
            .map(|m| {
                let m = m.as_ptr();
                // SAFETY: `m` is a live map of this object.
                unsafe {
                    MapInfo {
                        name: cstr(ffi::bpf_map__name(m)),
                        map_type: ffi::bpf_map__type(m),
                        key_size: ffi::bpf_map__key_size(m),
                        value_size: ffi::bpf_map__value_size(m),
                        max_entries: ffi::bpf_map__max_entries(m),
                    }
                }
            })
            .collect()
    }

    fn find_map(&self, matches: impl Fn(&str) -> bool) -> Option<NonNull<ffi::bpf_map>> {
        // SAFETY: map names are NUL-terminated strings owned by libbpf.
        self.raw_maps()
            .find(|m| matches(&unsafe { cstr(ffi::bpf_map__name(m.as_ptr())) }))
    }

    fn map(&self, name: &str) -> Result<NonNull<ffi::bpf_map>> {
        self.find_map(|n| n == name)
            .with_context(|| format!("BPF object has no map named {name}"))
    }

    fn map_fd(&self, name: &str) -> Result<c_int> {
        ensure!(self.loaded, "BPF object is not loaded");
        // SAFETY: the map belongs to this object.
        let fd = unsafe { ffi::bpf_map__fd(self.map(name)?.as_ptr()) };
        ensure!(fd >= 0, "map {name} has no file descriptor");
        Ok(fd)
    }

    /// Write the configuration into `.rodata`. Must precede [`Self::load`].
    pub fn set_config(&mut self, cfg: &KwConfig) -> Result<()> {
        ensure!(!self.loaded, "configuration is frozen after load");
        let map = self
            .find_map(|n| n.ends_with(".rodata"))
            .context("BPF object has no .rodata map")?;
        let mut size = 0usize;
        // SAFETY: the map belongs to this object and `size` is writable.
        let data = unsafe { ffi::bpf_map__initial_value(map.as_ptr(), &mut size) };
        ensure!(!data.is_null(), ".rodata has no initial value");
        ensure!(
            size == size_of::<KwConfig>(),
            ".rodata is {size} bytes but KwConfig is {} bytes; object and binary disagree",
            size_of::<KwConfig>()
        );
        // SAFETY: the sizes match and the region is writable before load.
        unsafe { ptr::write_unaligned(data.cast::<KwConfig>(), *cfg) };
        Ok(())
    }

    /// Create maps and run every program through the kernel verifier. Does
    /// not attach anything.
    pub fn load(&mut self) -> Result<()> {
        ensure!(!self.loaded, "already loaded");
        // SAFETY: `obj` is valid and not yet loaded.
        let err = unsafe { ffi::bpf_object__load(self.obj.as_ptr()) };
        if err != 0 {
            bail!(
                "bpf_object__load: {} (see libbpf log above)",
                io::Error::from_raw_os_error(-err)
            );
        }
        self.loaded = true;
        Ok(())
    }

    pub fn set_class(&self, comm: &str, class: Class) -> Result<()> {
        let key = comm_key(comm);
        let value = class as u32;
        let fd = self.map_fd(CLASS_MAP)?;
        // SAFETY: key and value match the map's declared sizes.
        let err = unsafe {
            ffi::bpf_map_update_elem(fd, key.as_ptr().cast(), ptr::from_ref(&value).cast(), 0)
        };
        ensure!(
            err == 0,
            "cannot classify {comm:?}: {}",
            io::Error::last_os_error()
        );
        Ok(())
    }

    /// Why the kernel unregistered the scheduler, if it has.
    pub fn exit_info(&self) -> Result<Option<ExitInfo>> {
        #[repr(C)]
        struct Raw {
            kind: u32,
            pad: u32,
            exit_code: i64,
            reason: [u8; EXIT_MSG_LEN],
            msg: [u8; EXIT_MSG_LEN],
        }
        let fd = self.map_fd(EXIT_MAP)?;
        let mut raw = Raw {
            kind: 0,
            pad: 0,
            exit_code: 0,
            reason: [0; EXIT_MSG_LEN],
            msg: [0; EXIT_MSG_LEN],
        };
        let key = 0u32;
        // SAFETY: `Raw` mirrors `struct kw_exit_info`.
        let err = unsafe {
            ffi::bpf_map_lookup_elem(
                fd,
                ptr::from_ref(&key).cast(),
                ptr::from_mut(&mut raw).cast(),
            )
        };
        ensure!(
            err == 0,
            "cannot read exit info: {}",
            io::Error::last_os_error()
        );
        Ok((raw.kind != 0).then(|| ExitInfo {
            kind: raw.kind,
            exit_code: raw.exit_code,
            reason: buf_to_string(&raw.reason),
            message: buf_to_string(&raw.msg),
        }))
    }

    /// Pin a loaded map into bpffs so other processes can read it.
    pub fn pin_map(&self, name: &str, path: &Path) -> Result<()> {
        let fd = self.map_fd(name)?;
        let path = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: valid fd and NUL-terminated path.
        let err = unsafe { ffi::bpf_obj_pin(fd, path.as_ptr()) };
        ensure!(
            err == 0,
            "cannot pin {name}: {}",
            io::Error::last_os_error()
        );
        Ok(())
    }

    /// Register the scheduler with the kernel. It stays active until the
    /// returned guard is dropped or this process exits.
    pub fn attach(&self) -> Result<StructOpsLink<'_>> {
        ensure!(self.loaded, "BPF object is not loaded");
        let map = self.map(OPS_MAP)?;
        // SAFETY: the struct_ops map belongs to this loaded object.
        let link = unsafe { ffi::bpf_map__attach_struct_ops(map.as_ptr()) };
        let link = NonNull::new(link)
            .ok_or_else(|| anyhow!("attaching struct_ops: {}", io::Error::last_os_error()))?;
        Ok(StructOpsLink {
            link,
            _object: PhantomData,
        })
    }

    /// Check that every kfunc and `sched_ext_ops` member the object refers to
    /// exists in the running kernel. Needs no privileges.
    pub fn check_kernel_btf(&self) -> Result<BtfReport> {
        // SAFETY: `obj` is valid; its BTF lives as long as the object.
        let object = unsafe { ffi::bpf_object__btf(self.obj.as_ptr()) };
        ensure!(!object.is_null(), "BPF object carries no BTF");
        let kernel = KernelBtf::load()?;

        let mut kfuncs = Vec::new();
        // SAFETY: ids below `btf__type_cnt` are valid type ids.
        unsafe {
            for id in 1..ffi::btf__type_cnt(object) {
                let ty = &*ffi::btf__type_by_id(object, id);
                if kind_of(ty) != BTF_KIND_FUNC {
                    continue;
                }
                // libbpf rewrites extern linkage on open, so select kfuncs by
                // namespace; the object's own functions never use it.
                let name = cstr(ffi::btf__name_by_offset(object, ty.name_off));
                if !(name.starts_with("scx_bpf_") || name.starts_with("bpf_")) {
                    continue;
                }
                let base = name.split("___").next().unwrap_or(&name).to_owned();
                ensure!(
                    kernel.find(&base, BTF_KIND_FUNC).is_some(),
                    "running kernel lacks kfunc {base}"
                );
                kfuncs.push(base);
            }
        }

        // SAFETY: both BTF handles are valid for the duration.
        let wanted = unsafe { struct_members(object, "sched_ext_ops") }
            .context("object BTF lacks struct sched_ext_ops")?;
        let have = unsafe { struct_members(kernel.0.as_ptr(), "sched_ext_ops") }
            .context("running kernel lacks struct sched_ext_ops")?;
        for member in &wanted {
            ensure!(
                have.contains(member),
                "running kernel's sched_ext_ops has no `{member}`; rebuild kernel-warp"
            );
        }

        kfuncs.sort();
        Ok(BtfReport {
            kfuncs,
            ops_members: wanted.len(),
        })
    }
}

impl Drop for BpfObject {
    fn drop(&mut self) {
        // SAFETY: `obj` is valid and closed exactly once.
        unsafe { ffi::bpf_object__close(self.obj.as_ptr()) };
    }
}

/// Live `struct_ops` registration; dropping it restores the default scheduler.
pub struct StructOpsLink<'a> {
    link: NonNull<ffi::bpf_link>,
    _object: PhantomData<&'a BpfObject>,
}

impl Drop for StructOpsLink<'_> {
    fn drop(&mut self) {
        // SAFETY: the link is valid and destroyed exactly once.
        let err = unsafe { ffi::bpf_link__destroy(self.link.as_ptr()) };
        if err != 0 {
            eprintln!(
                "warning: detaching scheduler: {}",
                io::Error::from_raw_os_error(-err)
            );
        }
    }
}

/// A per-CPU map opened through its bpffs pin.
pub struct PinnedMap(OwnedFd);

impl PinnedMap {
    pub fn open(path: &Path) -> io::Result<Self> {
        let path = CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)?;
        // SAFETY: NUL-terminated path.
        let fd = unsafe { ffi::bpf_obj_get(path.as_ptr()) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: we own the freshly returned descriptor.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    /// Look up a per-CPU value made of `words` u64s and sum it over CPUs,
    /// except that words for which `is_max` holds take the maximum.
    pub fn sum_percpu(
        &self,
        key: u32,
        words: usize,
        is_max: impl Fn(usize) -> bool,
    ) -> io::Result<Vec<u64>> {
        // SAFETY: no preconditions.
        let cpus = unsafe { ffi::libbpf_num_possible_cpus() };
        if cpus <= 0 {
            return Err(io::Error::other("cannot determine possible CPU count"));
        }
        let mut buf = vec![0u64; words * cpus as usize];
        // SAFETY: the buffer holds one value per possible CPU; callers pass
        // the value size of the pinned map.
        let err = unsafe {
            ffi::bpf_map_lookup_elem(
                self.0.as_raw_fd(),
                ptr::from_ref(&key).cast::<c_void>(),
                buf.as_mut_ptr().cast(),
            )
        };
        if err != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut total = vec![0u64; words];
        for per_cpu in buf.chunks_exact(words) {
            for (i, (sum, &v)) in total.iter_mut().zip(per_cpu).enumerate() {
                *sum = if is_max(i) {
                    (*sum).max(v)
                } else {
                    sum.wrapping_add(v)
                };
            }
        }
        Ok(total)
    }
}

struct KernelBtf(NonNull<ffi::btf>);

impl KernelBtf {
    fn load() -> Result<Self> {
        // SAFETY: no preconditions.
        NonNull::new(unsafe { ffi::btf__load_vmlinux_btf() })
            .map(Self)
            .ok_or_else(|| anyhow!("cannot load kernel BTF: {}", io::Error::last_os_error()))
    }

    fn find(&self, name: &str, kind: u32) -> Option<u32> {
        let name = CString::new(name).ok()?;
        // SAFETY: valid BTF and NUL-terminated name.
        let id = unsafe { ffi::btf__find_by_name_kind(self.0.as_ptr(), name.as_ptr(), kind) };
        u32::try_from(id).ok()
    }
}

impl Drop for KernelBtf {
    fn drop(&mut self) {
        // SAFETY: freed exactly once.
        unsafe { ffi::btf__free(self.0.as_ptr()) };
    }
}

fn kind_of(ty: &ffi::btf_type) -> u32 {
    (ty.info >> 24) & 0x1f
}

/// # Safety
/// `btf` must be a valid BTF handle.
unsafe fn struct_members(btf: *const ffi::btf, name: &str) -> Option<Vec<String>> {
    let name = CString::new(name).ok()?;
    // SAFETY: caller guarantees `btf`; struct types are followed by `vlen`
    // `btf_member` records.
    unsafe {
        let id = ffi::btf__find_by_name_kind(btf, name.as_ptr(), BTF_KIND_STRUCT);
        let ty = ffi::btf__type_by_id(btf, u32::try_from(id).ok()?);
        if ty.is_null() {
            return None;
        }
        let vlen = ((*ty).info & 0xffff) as usize;
        let members = std::slice::from_raw_parts(ty.add(1).cast::<ffi::btf_member>(), vlen);
        Some(
            members
                .iter()
                .map(|m| cstr(ffi::btf__name_by_offset(btf, m.name_off)))
                .collect(),
        )
    }
}

/// # Safety
/// `p` must be null or point to a NUL-terminated string.
unsafe fn cstr(p: *const c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: guaranteed by the caller.
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

fn buf_to_string(buf: &[u8]) -> String {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

/// Truncate a process name the way the kernel stores `task->comm`.
pub fn comm_key(comm: &str) -> [u8; COMM_LEN] {
    let mut key = [0u8; COMM_LEN];
    let len = comm.len().min(COMM_LEN - 1);
    key[..len].copy_from_slice(&comm.as_bytes()[..len]);
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tuning() -> Tuning {
        Tuning {
            slice_us: [3_000, 4_000, 8_000],
            starve_ms: 40,
            strict_overflow: true,
            preempt_interactive: true,
        }
    }

    #[test]
    fn comm_is_truncated_and_terminated() {
        let key = comm_key("a-very-long-process-name");
        assert_eq!(&key[..15], b"a-very-long-pro");
        assert_eq!(key[15], 0);
    }

    #[test]
    fn embedded_object_has_expected_programs_and_maps() {
        let obj = BpfObject::open(EMBEDDED_OBJECT).unwrap();
        let programs = obj.programs();
        for name in REQUIRED_PROGRAMS {
            assert!(programs.iter().any(|p| p.name == name), "missing {name}");
        }
        let maps = obj.maps();
        for name in [OPS_MAP, STATS_MAP, HIST_MAP, CLASS_MAP, EXIT_MAP] {
            assert!(maps.iter().any(|m| m.name == name), "missing {name}");
        }
        let size = |n: &str| maps.iter().find(|m| m.name == n).unwrap().value_size as usize;
        assert_eq!(size(STATS_MAP), crate::telemetry::STATS_WORDS * 8);
        assert_eq!(size(EXIT_MAP), 16 + 2 * EXIT_MSG_LEN);
        let hist = maps.iter().find(|m| m.name == HIST_MAP).unwrap();
        assert_eq!(hist.max_entries as usize, NR_CLASSES * NR_BUCKETS);
    }

    #[test]
    fn config_fits_rodata_exactly() {
        let mut obj = BpfObject::open(EMBEDDED_OBJECT).unwrap();
        let topology = Topology::detect().unwrap();
        let cfg = KwConfig::new(&topology, &tuning()).unwrap();
        obj.set_config(&cfg).unwrap();
    }

    #[test]
    fn object_matches_running_kernel() {
        let obj = BpfObject::open(EMBEDDED_OBJECT).unwrap();
        let report = obj.check_kernel_btf().unwrap();
        assert!(report.kfuncs.iter().any(|k| k == "scx_bpf_create_dsq"));
    }

    /// Everything `run` does except attaching, so it is safe while another
    /// sched_ext scheduler is live.
    #[test]
    #[ignore = "needs root: loads maps and programs into the kernel"]
    fn privileged_load_populate_and_read_back_without_attaching() {
        let mut obj = BpfObject::open(EMBEDDED_OBJECT).unwrap();
        let topology = Topology::detect().unwrap();
        obj.set_config(&KwConfig::new(&topology, &tuning()).unwrap())
            .unwrap();
        obj.load().unwrap();
        obj.set_class("pipewire", Class::AudioRt).unwrap();
        obj.set_class("a-very-long-process-name", Class::Background)
            .unwrap();
        assert_eq!(obj.exit_info().unwrap(), None);

        let pin = Path::new("/sys/fs/bpf").join(format!("kw-test-{}", std::process::id()));
        obj.pin_map(STATS_MAP, &pin).unwrap();
        let read = PinnedMap::open(&pin)
            .and_then(|m| m.sum_percpu(0, crate::telemetry::STATS_WORDS, |_| false));
        std::fs::remove_file(&pin).unwrap();
        assert_eq!(read.unwrap(), vec![0; crate::telemetry::STATS_WORDS]);
    }

    #[test]
    fn rejects_garbage_objects() {
        assert!(BpfObject::open(b"not an elf file").is_err());
        assert!(BpfObject::open(b"").is_err());
    }
}
